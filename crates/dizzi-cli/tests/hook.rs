//! The real `dizzi hook prompt-submit` binary, with no daemon running.

use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};

fn run_hook(home: &std::path::Path, prompt: &str) -> (bool, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_dizzi"))
        .env("DIZZI_AUTOSTART", "off")
        .args(["hook", "prompt-submit"])
        .env("DIZZI_HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let input = serde_json::json!({
        "prompt": prompt,
        "session_id": "s1",
        "transcript_path": "/nonexistent.jsonl",
        "cwd": "/work",
        "hook_event_name": "UserPromptSubmit"
    });
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    (out.status.success(), String::from_utf8(out.stdout).unwrap())
}

#[test]
fn normal_prompts_pass_through_silently() {
    let home = tempfile::tempdir().unwrap();
    let (ok, stdout) = run_hook(home.path(), "refactor the parser");
    assert!(ok);
    assert!(stdout.is_empty(), "{stdout}");
}

#[test]
fn feedback_without_daemon_is_blocked_and_saved_to_outbox() {
    let home = tempfile::tempdir().unwrap();
    let (ok, stdout) = run_hook(home.path(), "fb:^2 asked too many questions");
    assert!(ok);
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(v["decision"], "block");
    assert!(v["reason"]
        .as_str()
        .unwrap()
        .contains("dizzid is not running"));

    let files: Vec<_> = fs::read_dir(home.path().join("outbox"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1);
    let saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&files[0]).unwrap()).unwrap();
    assert_eq!(saved["comment"], "asked too many questions");
    assert_eq!(saved["anchor"]["turns_back"], 2);
    assert_eq!(saved["source"], "hook");
}

#[test]
fn empty_feedback_is_blocked_with_usage() {
    let home = tempfile::tempdir().unwrap();
    let (_, stdout) = run_hook(home.path(), "fb:");
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(v["decision"], "block");
    assert!(v["reason"].as_str().unwrap().contains("usage: fb:"));
}

#[test]
fn hooks_do_nothing_in_sessions_dizzi_launched() {
    let home = tempfile::tempdir().unwrap();
    for hook in ["prompt-submit", "post-tool", "stop"] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_dizzi"))
            .env("DIZZI_AUTOSTART", "off")
            .args(["hook", hook])
            .env("DIZZI_HOME", home.path())
            .env("DIZZI_HOOKS", "off")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // Larger than a pipe buffer, like a PostToolUse with long output:
        // the hook must read it all, or the host's write fails with EPIPE.
        let payload = serde_json::json!({
            "prompt": "fb: x",
            "session_id": "s1",
            "tool_response": "x".repeat(1 << 20),
        });
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .expect("the hook reads its whole input");
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{hook}");
        assert!(
            out.stdout.is_empty(),
            "{hook}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
    assert!(!home.path().join("outbox").exists(), "no feedback captured");
}

/// `dizzi hook review` with no daemon: nothing to wake, nothing printed
/// (the other hooks already report a daemon that is down).
#[test]
fn the_review_hook_is_quiet_without_a_daemon_or_for_codex() {
    let home = tempfile::tempdir().unwrap();
    for input in [
        r#"{"session_id": "s", "prompt_id": "p", "hook_event_name": "Stop", "stop_hook_active": false}"#,
        r#"{"session_id": "s", "turn_id": "t", "hook_event_name": "Stop"}"#,
    ] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_dizzi"))
            .env("DIZZI_AUTOSTART", "off")
            .args(["hook", "review"])
            .env("DIZZI_HOME", home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{input}");
        assert!(out.stdout.is_empty() && out.stderr.is_empty(), "{input}");
    }
}
