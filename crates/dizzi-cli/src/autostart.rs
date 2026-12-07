//! Starts dizzid (`dizzi daemon`) when a command that talks to it finds no
//! one listening, so an install needs no separate step to get the daemon
//! running, and replaces a dizzid from an older release, so an upgrade needs
//! none either. `DIZZI_AUTOSTART=off` turns starting off and
//! `DIZZI_DAEMON_REPLACE=off` keeps an older daemon (inspiration 15).

use std::fs::{self, DirBuilder, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use std::io::Write;

use anyhow::{bail, Context, Result};
use dizzi_client::DaemonClient;
use dizzi_contracts::{paths, rpc, Pong};
use rustix::fs::{flock, FlockOperation};
use rustix::io::Errno;
use rustix::process::{kill_process, test_kill_process, Pid, Signal};

/// Where a started dizzid writes its log, in the dizzi home.
pub const LOG_FILE: &str = "dizzid.log";
/// How long to wait for the socket. Startup is milliseconds; this bounds a
/// hook's delay when something is wrong.
const WAIT: Duration = Duration::from_secs(3);

pub fn enabled() -> bool {
    std::env::var("DIZZI_AUTOSTART").as_deref() != Ok("off")
}

pub fn log_path(home: &Path) -> PathBuf {
    home.join(LOG_FILE)
}

/// Makes sure dizzid is listening on `home`'s socket: true when this call
/// started it. An error says why it is not running and where its log is;
/// callers report it and carry on as they do when dizzid is down.
pub fn ensure(home: &Path) -> Result<bool> {
    let sock = paths::socket_path(home);
    if !enabled() {
        return Ok(false);
    }
    let stale = if UnixStream::connect(&sock).is_ok() {
        match older_daemon(&sock) {
            Some(d) => Some(d),
            None => return Ok(false),
        }
    } else {
        None
    };
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(home)
        .with_context(|| format!("create {}", home.display()))?;
    let log_path = log_path(home);
    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&log_path)
        .with_context(|| format!("open {}", log_path.display()))?;
    if let Some(old) = stale {
        replace(home, &old, &mut log)?;
    }
    let exe = std::env::current_exe().context("find the dizzi executable")?;
    let mut child = Command::new(&exe)
        .arg("daemon")
        .env("DIZZI_HOME", home)
        .stdin(Stdio::null())
        .stdout(log.try_clone().context("log file")?)
        .stderr(log)
        // Its own process group: Ctrl-C in the terminal that started it
        // does not stop it.
        .process_group(0)
        .spawn()
        .with_context(|| format!("start {} daemon", exe.display()))?;

    let deadline = Instant::now() + WAIT;
    loop {
        if UnixStream::connect(&sock).is_ok() {
            // Reaped if it exits while this process still runs.
            thread::spawn(move || child.wait());
            return Ok(true);
        }
        if let Some(status) = child.try_wait().context("wait for dizzid")? {
            // It exits at once when another dizzid holds the lock (a hook
            // started one a moment ago); wait for that one. Otherwise it
            // failed, and its log says why.
            if !lock_held(home)? {
                bail!(
                    "dizzid could not start ({status}); see {}",
                    log_path.display()
                );
            }
        }
        if Instant::now() >= deadline {
            bail!(
                "dizzid did not start within {}s; see {}",
                WAIT.as_secs(),
                log_path.display()
            );
        }
        thread::sleep(Duration::from_millis(25));
    }
}

/// Whether a running dizzid from an older release should make way for this
/// one. `DIZZI_DAEMON_REPLACE=off` keeps whatever is running.
pub fn replace_enabled() -> bool {
    std::env::var("DIZZI_DAEMON_REPLACE").as_deref() != Ok("off")
}

/// The listening dizzid, when it is from an older release than this binary
/// (an upgrade left it running). One that does not answer a ping is left
/// to the caller, which reports it as it reports any unreachable daemon.
fn older_daemon(sock: &Path) -> Option<Pong> {
    if !replace_enabled() {
        return None;
    }
    let pong: Pong = DaemonClient::new(sock.to_path_buf())
        .call(rpc::PING, &serde_json::json!({}))
        .ok()?;
    is_older(&pong.version, env!("CARGO_PKG_VERSION")).then_some(pong)
}

/// Stops `old` and waits for its lock to free, so the start that follows
/// takes over the socket. Interrupted work is recovered by the new dizzid
/// at startup, as after any crash.
fn replace(home: &Path, old: &Pong, log: &mut fs::File) -> Result<()> {
    let mine = env!("CARGO_PKG_VERSION");
    writeln!(
        log,
        "replacing dizzid {} (pid {}) with {mine}",
        old.version, old.pid
    )
    .context("write the dizzid log")?;
    let pid = Pid::from_raw(old.pid as i32)
        .with_context(|| format!("dizzid {} reported pid {}", old.version, old.pid))?;
    match kill_process(pid, Signal::TERM) {
        Ok(()) | Err(Errno::SRCH) => {}
        Err(e) => {
            return Err(e).with_context(|| format!("stop dizzid {} (pid {})", old.version, old.pid))
        }
    }
    let deadline = Instant::now() + WAIT;
    while lock_held(home)? || process_alive(pid) {
        if Instant::now() >= deadline {
            bail!(
                "dizzid {} (pid {}) did not stop within {}s to make way for {mine}",
                old.version,
                old.pid,
                WAIT.as_secs()
            );
        }
        thread::sleep(Duration::from_millis(25));
    }
    Ok(())
}

fn process_alive(pid: Pid) -> bool {
    // Signal 0 checks without sending; ESRCH means it is gone.
    !matches!(test_kill_process(pid), Err(Errno::SRCH))
}

/// Whether release `running` is older than `mine`. Versions are
/// `MAJOR.MINOR.PATCH` with an optional `-pre` suffix, which sorts before
/// the release. Anything unparsable is not older: a dev build or an odd
/// version is never stopped on a guess.
pub fn is_older(running: &str, mine: &str) -> bool {
    fn parse(v: &str) -> Option<([u64; 3], bool)> {
        let (core, pre) = match v.split_once('-') {
            Some((c, _)) => (c, true),
            None => (v, false),
        };
        let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
        let n = [parts.next()??, parts.next()??, parts.next()??];
        parts.next().is_none().then_some((n, pre))
    }
    match (parse(running), parse(mine)) {
        // Same numbers: only a pre-release under its release is older.
        (Some((a, a_pre)), Some((b, b_pre))) => a < b || (a == b && a_pre && !b_pre),
        _ => false,
    }
}

/// Whether a running dizzid holds `<home>/dizzid.lock`.
fn lock_held(home: &Path) -> Result<bool> {
    let path = home.join("dizzid.lock");
    let file = match fs::File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).with_context(|| format!("open {}", path.display())),
    };
    match flock(&file, FlockOperation::NonBlockingLockShared) {
        // Got it, so no one holds it; dropping the file releases it.
        Ok(()) => Ok(false),
        Err(Errno::WOULDBLOCK) => Ok(true),
        Err(e) => Err(e).with_context(|| format!("check {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::is_older;

    #[test]
    fn only_an_older_release_is_older() {
        assert!(is_older("0.0.5", "0.0.6"));
        assert!(is_older("0.9.9", "1.0.0"));
        assert!(is_older("0.0.7-rc.1", "0.0.7"));
        assert!(!is_older("0.0.6", "0.0.6"));
        assert!(!is_older("0.0.7", "0.0.6"));
        assert!(!is_older("0.0.7", "0.0.7-rc.1"));
        assert!(!is_older("0.0.10", "0.0.9"));
    }

    #[test]
    fn an_unparsable_version_is_never_older() {
        assert!(!is_older("dev", "0.0.6"));
        assert!(!is_older("0.0", "0.0.6"));
        assert!(!is_older("0.0.5.1", "0.0.6"));
        assert!(!is_older("0.0.5", "garbage"));
    }
}
