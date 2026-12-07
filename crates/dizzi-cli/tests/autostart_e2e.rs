//! A command that needs dizzid starts it (`dizzi daemon`) when it is not
//! running, on a fresh home with no config. Two at once leave one daemon;
//! a daemon that cannot start fails fast and says where its log is.

use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dizzi_client::DaemonClient;
use dizzi_contracts::{rpc, Pong};
use serde_json::json;

fn dizzi(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_dizzi"))
        .args(args)
        .env("DIZZI_HOME", home)
        .env_remove("DIZZI_AUTOSTART")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn ping(home: &Path) -> Option<Pong> {
    DaemonClient::new(home.join("dizzid.sock"))
        .call(rpc::PING, &json!({}))
        .ok()
}

/// Stops the daemon a test started, however the test ends.
struct Stop(Option<u32>);

impl Drop for Stop {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            Command::new("kill").arg(pid.to_string()).status().ok();
        }
    }
}

#[test]
fn a_fresh_home_gets_a_daemon_and_status_says_the_fixer_is_off() {
    let home = tempfile::tempdir().unwrap();
    let mut stop = Stop(None);

    let out = dizzi(home.path(), &["episodes"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pong = ping(home.path()).expect("dizzid was started");
    stop.0 = Some(pong.pid);
    assert!(
        pong.notices[0].starts_with("feedback fixer off"),
        "{:?}",
        pong.notices
    );

    let out = dizzi(home.path(), &["status"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(stdout.contains(&format!("(pid {})", pong.pid)), "{stdout}");
    assert!(stdout.contains("feedback fixer off"), "{stdout}");

    // A second command finds it running and starts nothing.
    dizzi(home.path(), &["episodes"]);
    assert_eq!(ping(home.path()).unwrap().pid, pong.pid);
}

#[test]
fn status_does_not_start_it_and_autostart_can_be_turned_off() {
    let home = tempfile::tempdir().unwrap();
    let out = dizzi(home.path(), &["status"]);
    assert!(!out.status.success());
    let out = Command::new(env!("CARGO_BIN_EXE_dizzi"))
        .args(["episodes"])
        .env("DIZZI_HOME", home.path())
        .env("DIZZI_AUTOSTART", "off")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(ping(home.path()).is_none());
}

#[test]
fn two_daemons_at_once_leave_one_running() {
    let home = tempfile::tempdir().unwrap();
    let start = || {
        Command::new(env!("CARGO_BIN_EXE_dizzi"))
            .arg("daemon")
            .env("DIZZI_HOME", home.path())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let (mut a, mut b) = (start(), start());
    let deadline = Instant::now() + Duration::from_secs(10);
    let (loser, winner) = loop {
        if let Some(s) = a.try_wait().unwrap() {
            break ((a, s), b);
        }
        if let Some(s) = b.try_wait().unwrap() {
            break ((b, s), a);
        }
        assert!(Instant::now() < deadline, "neither dizzid exited");
        std::thread::sleep(Duration::from_millis(25));
    };
    let _stop = Stop(Some(winner.id()));
    let (loser, status) = loser;
    assert!(!status.success());
    let stderr = std::io::read_to_string(loser.stderr.unwrap()).unwrap();
    assert!(stderr.contains("already running"), "{stderr}");
    let deadline = Instant::now() + Duration::from_secs(10);
    while ping(home.path()).is_none() {
        assert!(Instant::now() < deadline, "the winner never listened");
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(ping(home.path()).unwrap().pid, winner.id());
}

/// A stand-in for a dizzid from another release: it answers pings on the
/// socket with `version` and the pid of a `sleep` that plays its process.
/// Like a real daemon, the socket stops answering once that process dies.
struct FakeDaemon {
    pid: u32,
    gone: Arc<AtomicBool>,
}

impl FakeDaemon {
    fn start(home: &Path, version: &'static str) -> FakeDaemon {
        use std::io::{BufRead, BufReader, ErrorKind, Write};
        let mut process = Command::new("sleep").arg("60").spawn().unwrap();
        let pid = process.id();
        let gone = Arc::new(AtomicBool::new(false));
        let listener = std::os::unix::net::UnixListener::bind(home.join("dizzid.sock")).unwrap();
        listener.set_nonblocking(true).unwrap();
        let flag = gone.clone();
        std::thread::spawn(move || loop {
            // Reaped here, so a killed one does not linger as a zombie.
            if process.try_wait().unwrap().is_some() {
                flag.store(true, Ordering::SeqCst);
                return; // drops the listener: connects are refused
            }
            let stream = match listener.accept() {
                Ok((s, _)) => s,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(e) => panic!("accept: {e}"),
            };
            stream.set_nonblocking(false).unwrap();
            let mut line = String::new();
            if BufReader::new(&stream).read_line(&mut line).is_err() {
                continue;
            }
            // A bare connect (the liveness probe) sends nothing.
            let Ok(req) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            let reply = json!({"jsonrpc": "2.0", "id": req["id"],
                "result": {"version": version, "pid": pid, "notices": []}});
            writeln!(&stream, "{reply}").ok();
        });
        FakeDaemon { pid, gone }
    }

    fn exited(&self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if self.gone.load(Ordering::SeqCst) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        false
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        Command::new("kill").arg(self.pid.to_string()).status().ok();
    }
}

#[test]
fn a_daemon_from_an_older_release_is_replaced() {
    let home = tempfile::tempdir().unwrap();
    let old = FakeDaemon::start(home.path(), "0.0.1");
    let mut stop = Stop(None);

    let out = dizzi(home.path(), &["episodes"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(old.exited(), "the old daemon was not stopped");
    let pong = ping(home.path()).expect("a new dizzid was started");
    stop.0 = Some(pong.pid);
    assert_eq!(pong.version, env!("CARGO_PKG_VERSION"));
    let log = fs::read_to_string(home.path().join("dizzid.log")).unwrap();
    assert!(log.contains("replacing dizzid 0.0.1"), "{log}");
}

#[test]
fn a_newer_daemon_is_left_alone_and_replacing_can_be_turned_off() {
    let home = tempfile::tempdir().unwrap();
    let newer = FakeDaemon::start(home.path(), "999.0.0");
    dizzi(home.path(), &["episodes"]);
    assert!(!newer.exited(), "a newer daemon was stopped");
    assert_eq!(ping(home.path()).unwrap().version, "999.0.0");

    let home = tempfile::tempdir().unwrap();
    let old = FakeDaemon::start(home.path(), "0.0.1");
    Command::new(env!("CARGO_BIN_EXE_dizzi"))
        .args(["episodes"])
        .env("DIZZI_HOME", home.path())
        .env_remove("DIZZI_AUTOSTART")
        .env("DIZZI_DAEMON_REPLACE", "off")
        .output()
        .unwrap();
    assert!(
        !old.exited(),
        "replacing was off but the daemon was stopped"
    );
    assert_eq!(ping(home.path()).unwrap().version, "0.0.1");
}

#[test]
fn a_daemon_that_cannot_start_fails_fast_and_names_its_log() {
    let home = tempfile::tempdir().unwrap();
    let plain = home.path().join("plain");
    fs::create_dir(&plain).unwrap();
    fs::write(
        home.path().join("config.toml"),
        format!("repo = {:?}\n", plain.display().to_string()),
    )
    .unwrap();

    let t = Instant::now();
    let out = dizzi(home.path(), &["episodes"]);
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("dizzid could not start"), "{stderr}");
    assert!(stderr.contains("dizzid.log"), "{stderr}");
    let log = fs::read_to_string(home.path().join("dizzid.log")).unwrap();
    assert!(log.contains("is not a git repository"), "{log}");
    assert!(ping(home.path()).is_none());
}
