//! End-to-end: real dizzid binary over its socket, with a scripted
//! reviewer. A verified turn with edits is reviewed and its findings come
//! back as a wake; the woken continuation is linked, not reviewed; the
//! report counts both.

use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use dizzi_client::DaemonClient;
use dizzi_contracts::{
    rpc, HookContext, Pong, ReviewOutcome, ReviewReport, ReviewReportRequest, ReviewRequested,
    ToolEnded,
};
use serde_json::{json, Value};

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

fn start(home: &Path) -> (Daemon, DaemonClient) {
    let child = Command::new(env!("CARGO_BIN_EXE_dizzi"))
        .arg("daemon")
        .env("DIZZI_HOME", home)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let daemon = Daemon(child);
    let client = DaemonClient::new(home.join("dizzid.sock")).with_timeout(Duration::from_secs(60));
    let deadline = Instant::now() + Duration::from_secs(10);
    while client.call::<_, Pong>(rpc::PING, &json!({})).is_err() {
        assert!(Instant::now() < deadline, "dizzid did not start");
        thread::sleep(Duration::from_millis(50));
    }
    (daemon, client)
}

fn tool(repo: &Path, prompt: &str, id: &str, name: &str, input: Value) -> ToolEnded {
    ToolEnded {
        session_id: "s1".into(),
        prompt_id: Some(prompt.into()),
        tool_use_id: id.into(),
        tool_name: name.into(),
        tool_input: input,
        outcome: "ok".into(),
        exit_code: Some(0),
        output_tail: "test result: ok. 3 passed".into(),
        duration_ms: Some(5),
        cwd: Some(repo.display().to_string()),
        transcript_path: None,
        host: None,
    }
}

fn stop(repo: &Path, prompt: &str, active: bool) -> ReviewRequested {
    ReviewRequested {
        session_id: "s1".into(),
        prompt_id: Some(prompt.into()),
        stop_hook_active: active,
        last_message: Some("Fixed the parser; tests pass.".into()),
        cwd: Some(repo.display().to_string()),
        transcript_path: None,
    }
}

#[test]
fn a_reviewed_turn_wakes_over_the_socket() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/parse.rs"), "pub fn parse() {}\n").unwrap();
    for args in [
        &["init", "-q"][..],
        &["add", "."],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-qm",
            "init",
        ],
    ] {
        let ok = Command::new("git")
            .args(args)
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap()
            .success();
        assert!(ok, "{args:?}");
    }
    let repo = fs::canonicalize(&repo).unwrap();
    let home = tmp.path().join("h");
    fs::create_dir_all(&home).unwrap();
    // The reviewer checks it was given the turn's base commit, then answers.
    let script = r#"grep -q 'git diff [0-9a-f]\{7,\}' "$DIZZI_REVIEW_INSTRUCTIONS" || exit 9
cat > "$DIZZI_REVIEW_RESULT" <<'EOF'
{"findings": [{"severity": "P0", "file": "src/parse.rs", "line": 1, "summary": "Drops the last token.", "failure_scenario": "Input `a b` parses as `a`."}]}
EOF"#;
    fs::write(
        home.join("config.toml"),
        format!(
            "repo = {:?}\n[memory]\nsurface = false\nsleep = false\n[prediction]\npredictions = false\n[review]\nwithhold_rate = 0.0\n[review.reviewer]\nkind = \"command\"\nargv = [\"sh\", \"-c\", {:?}]\n",
            repo.display().to_string(),
            script
        ),
    )
    .unwrap();
    let file = repo.join("src/parse.rs");
    let (_d, c) = start(&home);

    fs::write(&file, "pub fn parse() { /* changed */ }\n").unwrap();
    let edit = tool(
        &repo,
        "p1",
        "t1",
        "Edit",
        json!({"file_path": file.display().to_string()}),
    );
    let _: HookContext = c.call(rpc::EPISODE_END, &edit).unwrap();
    let check = tool(&repo, "p1", "t2", "Bash", json!({"command": "cargo test"}));
    let _: HookContext = c.call(rpc::EPISODE_END, &check).unwrap();

    let o: ReviewOutcome = c.call(rpc::REVIEW_TURN, &stop(&repo, "p1", false)).unwrap();
    let wake = o.wake.expect("the P0 finding wakes the session");
    assert!(
        wake.contains("[P0] src/parse.rs:1: Drops the last token."),
        "{wake}"
    );

    // The woken continuation fixes it and stops twice; neither is reviewed.
    let fix = tool(
        &repo,
        "f1",
        "t3",
        "Edit",
        json!({"file_path": file.display().to_string()}),
    );
    let _: HookContext = c.call(rpc::EPISODE_END, &fix).unwrap();
    for _ in 0..2 {
        let o: ReviewOutcome = c.call(rpc::REVIEW_TURN, &stop(&repo, "f1", true)).unwrap();
        assert_eq!(o.wake, None);
    }

    let r: ReviewReport = c
        .call(rpc::REVIEW_REPORT, &ReviewReportRequest { since: 0 })
        .unwrap();
    assert_eq!((r.reviewed.turns, r.withheld.turns), (1, 0));
    assert_eq!(r.reviewed.wake_worthy, 1);
    assert_eq!((r.woke, r.fix_linked, r.fix_changed_code), (1, 1, 1));
    assert_eq!(r.reviewed.statuses[0].name, "done");
}
