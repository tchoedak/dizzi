//! Starts dizzid (`dizzi daemon`) when a command that talks to it finds no
//! one listening, so an install needs no separate step to get the daemon
//! running. `DIZZI_AUTOSTART=off` turns it off (inspiration 15).

use std::fs::{self, DirBuilder, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use dizzi_contracts::paths;
use rustix::fs::{flock, FlockOperation};
use rustix::io::Errno;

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
    if !enabled() || UnixStream::connect(&sock).is_ok() {
        return Ok(false);
    }
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(home)
        .with_context(|| format!("create {}", home.display()))?;
    let log_path = log_path(home);
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&log_path)
        .with_context(|| format!("open {}", log_path.display()))?;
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
