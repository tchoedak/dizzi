//! End-to-end: the real `dizzi run -p` binary against a stub Messages API
//! and a real dizzid. The turn writes code, the evidence gate blocks the
//! stop until `make test` passes, the review (a scripted reviewer) wakes the
//! session, and the woken turn is linked as the review's fix turn.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use dizzi_client::DaemonClient;
use dizzi_contracts::{
    rpc, GateReport, GateReportRequest, Pong, ReviewReport, ReviewReportRequest,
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
    let client = DaemonClient::new(home.join("dizzid.sock"));
    let deadline = Instant::now() + Duration::from_secs(10);
    while client.call::<_, Pong>(rpc::PING, &json!({})).is_err() {
        assert!(Instant::now() < deadline, "dizzid did not start");
        thread::sleep(Duration::from_millis(50));
    }
    (daemon, client)
}

/// The `dizzi` binary, built with dizzid as part of this package.
fn dizzi_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_dizzi"))
}

type Seen = Arc<Mutex<Vec<(HashMap<String, String>, Value)>>>;

/// A Messages API that answers each request with the next scripted reply.
fn stub(replies: Vec<Value>) -> (String, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let replies = Arc::new(Mutex::new(replies.into_iter().rev().collect::<Vec<_>>()));
    let s = seen.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let (seen, replies) = (s.clone(), replies.clone());
            thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let mut headers = HashMap::new();
                    loop {
                        let mut h = String::new();
                        reader.read_line(&mut h).unwrap();
                        let h = h.trim_end();
                        if h.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = h.split_once(':') {
                            headers.insert(k.trim().to_lowercase(), v.trim().to_string());
                        }
                    }
                    let len: usize = headers
                        .get("content-length")
                        .and_then(|l| l.parse().ok())
                        .unwrap_or(0);
                    let mut body = vec![0; len];
                    reader.read_exact(&mut body).unwrap();
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    seen.lock().unwrap().push((headers, body));
                    let reply = replies.lock().unwrap().pop();
                    let (status, ctype, text) = match reply {
                        // `{"raw": ...}` is sent as is: a broken stream.
                        Some(r) if r.get("raw").is_some() => (
                            "200 OK",
                            "text/event-stream",
                            r["raw"].as_str().unwrap().to_string(),
                        ),
                        Some(r) => ("200 OK", "text/event-stream", dizzi_loop::sse::encode(&r)),
                        None => (
                            "400 Bad Request",
                            "application/json",
                            json!({"error": {"message": "script ran out"}}).to_string(),
                        ),
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\n\r\n{text}",
                        text.len()
                    );
                    if stream.write_all(resp.as_bytes()).is_err() {
                        return;
                    }
                }
            });
        }
    });
    (url, seen)
}

fn reply(stop: &str, content: Value) -> Value {
    json!({"id": "msg", "type": "message", "role": "assistant", "model": "claude-opus-5-5",
        "stop_reason": stop, "content": content,
        "usage": {"input_tokens": 100, "output_tokens": 20, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}})
}

fn git(repo: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(args)
        .current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

#[test]
fn dizzi_run_works_a_turn_through_the_gate_and_the_review() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("Makefile"),
        "test:\n\t@test -f src/lib.rs && echo ok\n",
    )
    .unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "."]);
    git(
        &repo,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-qm",
            "init",
        ],
    );
    let repo = fs::canonicalize(&repo).unwrap();
    let home = tmp.path().join("h");
    fs::create_dir_all(&home).unwrap();
    let reviewer = r#"cat > "$DIZZI_REVIEW_RESULT" <<'EOF'
{"findings": [{"severity": "P1", "file": "src/lib.rs", "line": 1, "summary": "f is never called.", "failure_scenario": "Nothing uses it."}]}
EOF"#;
    fs::write(
        home.join("config.toml"),
        format!(
            "repo = {:?}\n[memory]\nsleep = false\n[review]\nwithhold_rate = 0.0\n[review.reviewer]\nkind = \"command\"\nargv = [\"sh\", \"-c\", {:?}]\n",
            repo.display().to_string(),
            reviewer
        ),
    )
    .unwrap();
    let (_d, c) = start(&home);

    let (url, seen) = stub(vec![
        reply(
            "tool_use",
            json!([
                {"type": "thinking", "thinking": "", "signature": "sig"},
                {"type": "tool_use", "id": "toolu_1", "name": "write_file",
                 "input": {"path": "src/lib.rs", "content": "pub fn f() {}\n"}}
            ]),
        ),
        reply(
            "end_turn",
            json!([{"type": "text", "text": "Wrote src/lib.rs."}]),
        ),
        reply(
            "tool_use",
            json!([
                {"type": "tool_use", "id": "toolu_2", "name": "bash",
                 "input": {"command": "make test", "timeout_secs": null}}
            ]),
        ),
        reply(
            "end_turn",
            json!([{"type": "text", "text": "Done; make test passes."}]),
        ),
        reply(
            "end_turn",
            json!([{"type": "text", "text": "Checked the finding: f is the public API, so it stays."}]),
        ),
    ]);
    let out = Command::new(dizzi_bin())
        .env("DIZZI_AUTOSTART", "off")
        .args(["run", "-p", "add a library with f", "--no-sandbox"])
        .current_dir(&repo)
        .env("DIZZI_HOME", &home)
        .env("CLAUDE_CONFIG_DIR", &home)
        .env("ANTHROPIC_BASE_URL", &url)
        .env("ANTHROPIC_API_KEY", format!("test-{}", "key"))
        .env_remove("DIZZI_HOOKS")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stdout.contains("dizzi gate:"), "{stdout}");
    assert!(
        stdout.contains("Done; make test passes.") && stdout.contains("Checked the finding"),
        "{stdout}"
    );
    assert!(
        stderr.contains("dizzi review: a second model found something"),
        "{stderr}"
    );
    assert_eq!(
        fs::read_to_string(repo.join("src/lib.rs")).unwrap(),
        "pub fn f() {}\n"
    );

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 5, "requests: {}", seen.len());
    let (headers, first) = &seen[0];
    assert_eq!(headers["anthropic-version"], "2026-10-21");
    assert_eq!(headers["x-api-key"], "test-key");
    assert!(headers["anthropic-beta"].contains("server-side-fallback"));
    assert!(headers["anthropic-beta"].contains("mid-conversation-system-clear-at"));
    let system = first["system"][0]["text"].as_str().unwrap();
    assert!(
        system.contains("predict:") && system.contains("later:"),
        "{system}"
    );
    // The gate's feedback reached the model, and the thinking block went
    // back unchanged.
    let third = seen[2].1["messages"].as_array().unwrap();
    assert_eq!(third[2]["content"][0]["signature"], "sig");
    assert!(third[third.len() - 2]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Stop hook feedback (dizzi evidence gate)"));
    // Every request ends with the workspace header, rendered from what the
    // loop saw: the gate's request knows the edit and no check yet.
    let header = |i: usize| {
        let last = seen[i].1["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .clone();
        assert_eq!(
            (last["role"].as_str(), last["clear_at"].as_str()),
            (Some("system"), Some("next_user_message"))
        );
        last["content"].as_str().unwrap().to_string()
    };
    let h = header(2);
    assert!(h.contains("goal: add a library with f"), "{h}");
    assert!(
        h.contains("evidence: code changed since the last passing check"),
        "{h}"
    );
    assert!(h.contains("sandbox: OFF") && h.contains("git: "), "{h}");
    let h = header(4);
    assert!(h.contains("now: answering a second model's review"), "{h}");
    assert!(h.contains("last check: `make test` passed"), "{h}");
    // The review's findings started the last turn.
    let msgs = seen[4].1["messages"].as_array().unwrap();
    let last = msgs[msgs.len() - 2].clone();
    assert!(
        last["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("f is never called."),
        "{last}"
    );

    let g: GateReport = c
        .call(rpc::GATE_REPORT, &GateReportRequest { since: 0 })
        .unwrap();
    assert_eq!(g.blocked, 1, "{g:?}");
    let r: ReviewReport = c
        .call(rpc::REVIEW_REPORT, &ReviewReportRequest { since: 0 })
        .unwrap();
    assert_eq!((r.reviewed.turns, r.woke, r.fix_linked), (1, 1, 1), "{r:?}");
    // The reviewer's brief carried the human's prompt, read from the
    // transcript dizzi run wrote.
    let briefs: Vec<PathBuf> = fs::read_dir(home.join("review"))
        .unwrap()
        .map(|e| e.unwrap().path().join("instructions.md"))
        .collect();
    let brief = fs::read_to_string(&briefs[0]).unwrap();
    assert!(brief.contains("add a library with f"), "{brief}");
    // Every response is recorded with its model and usage, so a report can
    // price the session from the transcript.
    let sessions: Vec<PathBuf> = fs::read_dir(home.join("sessions"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(sessions.len(), 1);
    let replies: Vec<Value> = fs::read_to_string(&sessions[0])
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|e| e["type"] == "assistant")
        .collect();
    assert_eq!(replies.len(), 5);
    for r in &replies {
        assert_eq!(r["message"]["model"], "claude-opus-5-5", "{r}");
        assert_eq!(r["message"]["usage"]["output_tokens"], 20, "{r}");
    }
}

#[test]
fn the_repl_reads_prompts_until_exit_and_runs_without_a_daemon() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("h");
    fs::create_dir_all(&home).unwrap();
    let (url, seen) = stub(vec![
        reply(
            "end_turn",
            json!([{"type": "text", "text": "Hello from the stub."}]),
        ),
        reply(
            "end_turn",
            json!([{"type": "text", "text": "Second answer."}]),
        ),
    ]);
    let mut child = Command::new(dizzi_bin())
        .env("DIZZI_AUTOSTART", "off")
        .args(["run", "--no-sandbox"])
        .current_dir(tmp.path())
        .env("DIZZI_HOME", &home)
        .env("CLAUDE_CONFIG_DIR", &home)
        .env("ANTHROPIC_BASE_URL", &url)
        .env("ANTHROPIC_API_KEY", format!("test-{}", "key"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"hi\n\nsecond\n/exit\nnever sent\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stdout.contains("Hello from the stub.") && stdout.contains("Second answer."),
        "{stdout}"
    );
    assert!(stderr.contains("dizzid is not running"), "{stderr}");
    let seen = seen.lock().unwrap();
    assert_eq!(
        seen.len(),
        2,
        "the blank line is skipped and nothing after /exit is sent"
    );
    // The second request carries the whole conversation.
    // prompt, header, reply, prompt, header
    assert_eq!(seen[1].1["messages"].as_array().unwrap().len(), 5);
}

/// `/new` starts a second session and `/resume 2` takes the first one up
/// again in the same REPL: its next request carries its own conversation,
/// not the one left, and goes on in its transcript.
#[test]
fn the_repl_starts_a_new_session_and_resumes_the_old_one_in_place() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("h");
    fs::create_dir_all(&home).unwrap();
    let (url, seen) = stub(vec![
        reply("end_turn", json!([{"type": "text", "text": "One."}])),
        reply("end_turn", json!([{"type": "text", "text": "Elsewhere."}])),
        reply("end_turn", json!([{"type": "text", "text": "Two."}])),
    ]);
    let mut child = Command::new(dizzi_bin())
        .env("DIZZI_AUTOSTART", "off")
        .args(["run", "--no-sandbox", "--no-daemon", "--no-review"])
        .current_dir(tmp.path())
        .env("DIZZI_HOME", &home)
        .env("CLAUDE_CONFIG_DIR", &home)
        .env("ANTHROPIC_BASE_URL", &url)
        .env("ANTHROPIC_API_KEY", format!("test-{}", "key"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"first\n/new\nother\n/resume\n/resume 9\n/resume 1\n/resume 2\nsecond\n/exit\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");

    assert!(stderr.contains("newest first"), "{stderr}");
    assert!(
        stderr.contains("1 prompt  \"other\"  (this one)")
            && stderr.contains("1 prompt  \"first\""),
        "{stderr}"
    );
    assert!(stderr.contains("no session 9"), "{stderr}");
    assert!(stderr.contains("already in session"), "{stderr}");
    assert!(
        stderr.contains("resumed session") && stderr.contains("1 prompts so far, last: \"first\""),
        "{stderr}"
    );

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 3, "listing and refusals send nothing");
    let (first, resumed) = (&seen[0].1, &seen[2].1);
    let sent = resumed["messages"].to_string();
    assert!(
        sent.contains("first") && sent.contains("One.") && sent.contains("second"),
        "{sent}"
    );
    assert!(
        !sent.contains("other") && !sent.contains("Elsewhere."),
        "{sent}"
    );
    assert_eq!(resumed["system"], first["system"]);
    let before = first["messages"].as_array().unwrap();
    assert_eq!(
        serde_json::to_string(&resumed["messages"].as_array().unwrap()[..before.len()]).unwrap(),
        serde_json::to_string(before).unwrap(),
        "the resumed request extends the first session's byte for byte"
    );
    assert_eq!(
        fs::read_dir(home.join("sessions")).unwrap().count(),
        2,
        "the resumed session goes on in its own transcript"
    );
}

#[test]
fn the_bash_tool_does_not_see_the_api_key() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("h");
    fs::create_dir_all(&home).unwrap();
    let (url, seen) = stub(vec![
        reply(
            "tool_use",
            json!([{"type": "tool_use", "id": "t1", "name": "bash",
                "input": {"command": "echo \"key=[$ANTHROPIC_API_KEY] token=[$ANTHROPIC_AUTH_TOKEN] home=[$DIZZI_HOME]\"",
                    "timeout_secs": null, "full_output": null}}]),
        ),
        reply("end_turn", json!([{"type": "text", "text": "Done."}])),
    ]);
    let key = format!("test-{}", "key");
    let out = Command::new(dizzi_bin())
        .env("DIZZI_AUTOSTART", "off")
        .args([
            "run",
            "-p",
            "show the env",
            "--no-sandbox",
            "--no-daemon",
            "--no-review",
        ])
        .current_dir(tmp.path())
        .env("DIZZI_HOME", &home)
        .env("CLAUDE_CONFIG_DIR", &home)
        .env("ANTHROPIC_BASE_URL", &url)
        .env("ANTHROPIC_API_KEY", &key)
        .env("ANTHROPIC_AUTH_TOKEN", &key)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    let sent = seen[1].1.to_string();
    assert!(sent.contains("key=[] token=[] home=["), "{sent}");
    assert!(!sent.contains(&key), "the key reached the model: {sent}");
}

#[test]
fn a_stream_that_breaks_is_sent_again_and_only_the_whole_answer_is_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("h");
    fs::create_dir_all(&home).unwrap();
    let answer = reply(
        "end_turn",
        json!([{"type": "text", "text": "The whole answer."}]),
    );
    let full = dizzi_loop::sse::encode(&answer);
    let broken = full[..full.find("message_delta").unwrap()].to_string();
    let (url, seen) = stub(vec![json!({"raw": broken}), answer]);
    let out = Command::new(dizzi_bin())
        .env("DIZZI_AUTOSTART", "off")
        .args([
            "run",
            "-p",
            "hi",
            "--no-sandbox",
            "--no-daemon",
            "--no-review",
        ])
        .current_dir(tmp.path())
        .env("DIZZI_HOME", &home)
        .env("CLAUDE_CONFIG_DIR", &home)
        .env("ANTHROPIC_BASE_URL", &url)
        .env("ANTHROPIC_API_KEY", format!("test-{}", "key"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("the response stream broke")
            && stdout.contains("sending the request again"),
        "{stdout}"
    );
    assert!(stdout.ends_with("The whole answer.\n"), "{stdout}");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "the request was sent again once");
    assert_eq!(seen[0].1["stream"], true);
    assert_eq!(seen[0].1, seen[1].1, "the retry is the same request");
    // The transcript holds one answer: the broken attempt left nothing.
    let sessions = home.join("sessions");
    let t = fs::read_dir(&sessions)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let assistants = fs::read_to_string(t)
        .unwrap()
        .lines()
        .filter(|l| l.contains("\"type\":\"assistant\""))
        .count();
    assert_eq!(assistants, 1);
}

/// A refusal the server's own fallback did not serve is sent again, as it
/// was, to the fallback model with the fallback credit, and the turn ends
/// with the fallback model's answer instead of the refusal.
#[test]
fn a_refusal_without_a_server_fallback_is_recovered_on_the_fallback_model() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("h");
    fs::create_dir_all(&home).unwrap();
    let token = format!("credit-{}", 7);
    let mut refused = reply(
        "refusal",
        json!([{"type": "thinking", "thinking": "", "signature": "sig-1"}]),
    );
    refused["stop_details"] = json!({"type": "refusal", "category": "cyber",
        "fallback_credit_token": token, "fallback_has_prefill_claim": false,
        "recommended_model": null});
    let mut answer = reply("end_turn", json!([{"type": "text", "text": "Answered."}]));
    answer["model"] = json!("claude-opus-4-8");
    let (url, seen) = stub(vec![refused, answer]);
    let out = Command::new(dizzi_bin())
        .env("DIZZI_AUTOSTART", "off")
        .args([
            "run",
            "--no-sandbox",
            "--no-daemon",
            "--no-review",
            "-p",
            "explain the scanner",
        ])
        .current_dir(tmp.path())
        .env("DIZZI_HOME", &home)
        .env("CLAUDE_CONFIG_DIR", &home)
        .env("ANTHROPIC_BASE_URL", &url)
        .env("ANTHROPIC_API_KEY", format!("test-{}", "key"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    // Retry notices are shown with the turn, on stdout.
    let shown = format!("{}{stderr}", String::from_utf8_lossy(&out.stdout));
    assert!(
        shown.contains("declined (cyber); sending it to claude-opus-4-8"),
        "{shown}"
    );
    assert!(shown.contains("Answered."), "{shown}");

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    let (first, retry) = (&seen[0].1, &seen[1].1);
    assert_eq!(
        (&first["model"], &first["fallbacks"]),
        (&json!("claude-opus-5-5"), &json!("default"))
    );
    assert_eq!(retry["model"], "claude-opus-4-8");
    assert_eq!(retry["fallback_credit_token"], json!(token));
    assert!(retry.get("fallbacks").is_none());
    for k in ["system", "messages", "tools", "thinking", "output_config"] {
        assert_eq!(retry[k], first[k], "{k} must match the refused request");
    }
    assert!(seen[0]
        .0
        .get("anthropic-beta")
        .is_some_and(|b| b.contains("fallback-credit-2026-07-01")));

    // Both attempts are in the transcript's usage; the answer is recorded.
    let t = fs::read_dir(home.join("sessions"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let entry: Value = fs::read_to_string(t)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|e| e["type"] == "assistant")
        .unwrap();
    assert_eq!(entry["message"]["model"], "claude-opus-4-8");
    assert_eq!(entry["message"]["usage"]["input_tokens"], 200);
}

#[test]
fn a_resumed_session_extends_the_last_request_byte_for_byte() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("h");
    fs::create_dir_all(&home).unwrap();
    let (url, seen) = stub(vec![
        reply(
            "tool_use",
            json!([{"type": "thinking", "thinking": "", "signature": "sig-1"},
                {"type": "tool_use", "id": "t1", "name": "bash",
                "input": {"command": "echo hi", "timeout_secs": null, "full_output": null}}]),
        ),
        reply("end_turn", json!([{"type": "text", "text": "Said hi."}])),
        reply("end_turn", json!([{"type": "text", "text": "Second."}])),
        reply("end_turn", json!([{"type": "text", "text": "Third."}])),
    ]);
    let dizzi = |args: &[&str]| {
        Command::new(dizzi_bin())
            .env("DIZZI_AUTOSTART", "off")
            .args(["run", "--no-sandbox", "--no-daemon", "--no-review"])
            .args(args)
            .current_dir(tmp.path())
            .env("DIZZI_HOME", &home)
            .env("CLAUDE_CONFIG_DIR", &home)
            .env("ANTHROPIC_BASE_URL", &url)
            .env("ANTHROPIC_API_KEY", format!("test-{}", "key"))
            .output()
            .unwrap()
    };
    let ok = |out: &std::process::Output| {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    ok(&dizzi(&["-p", "say hi", "--effort", "low"]));

    // Resumed on another model: a switch, recorded, with the history sent
    // as it was (the thinking too: the API drops what a model cannot read).
    let out = dizzi(&[
        "--resume",
        "-p",
        "now say bye",
        "--model",
        "claude-sonnet-5-5",
    ]);
    ok(&out);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("1 prompts so far, last: \"say hi\""),
        "{stderr}"
    );

    // Resumed again without --model: it stays on the model switched to.
    ok(&dizzi(&["--resume", "-p", "and again"]));

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 4);
    let models: Vec<&Value> = seen.iter().map(|s| &s.1["model"]).collect();
    assert_eq!(
        models,
        [
            "claude-opus-5-5",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-sonnet-5-5"
        ]
    );
    let (last, resumed) = (&seen[1].1, &seen[2].1);
    assert_eq!(resumed["system"], last["system"]);
    assert_eq!(resumed["output_config"]["effort"], "low");
    let before = last["messages"].as_array().unwrap();
    let after = resumed["messages"].as_array().unwrap();
    // The resumed request is the last one, then the answer to it, the new
    // prompt and a fresh header.
    assert_eq!(
        serde_json::to_string(&after[..before.len()]).unwrap(),
        serde_json::to_string(before).unwrap()
    );
    assert_eq!(after[before.len()]["content"][0]["text"], "Said hi.");
    assert_eq!(after[before.len() + 1]["content"], "now say bye");
    let header = after.last().unwrap()["content"].as_str().unwrap();
    assert!(
        header.contains("goal: now say bye") && header.contains("turn 2 · request 3"),
        "{header}"
    );
    // One session, one transcript.
    assert_eq!(fs::read_dir(home.join("sessions")).unwrap().count(), 1);
}

#[test]
fn a_session_past_its_nap_limit_naps_mid_turn_and_resumes_after_the_nap() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("h");
    fs::create_dir_all(&home).unwrap();
    let (url, seen) = stub(vec![
        reply(
            "tool_use",
            json!([{"type": "tool_use", "id": "t1", "name": "bash",
                "input": {"command": "echo hi", "timeout_secs": null, "full_output": null}}]),
        ),
        reply(
            "end_turn",
            json!([{"type": "text", "text": "CHECKPOINT: echo hi ran; report it"}]),
        ),
        reply("end_turn", json!([{"type": "text", "text": "Said hi."}])),
        reply("end_turn", json!([{"type": "text", "text": "Second."}])),
    ]);
    let dizzi = |args: &[&str]| {
        Command::new(dizzi_bin())
            .env("DIZZI_AUTOSTART", "off")
            .args(["run", "--no-sandbox", "--no-daemon", "--no-review"])
            .args(args)
            .current_dir(tmp.path())
            .env("DIZZI_HOME", &home)
            .env("CLAUDE_CONFIG_DIR", &home)
            .env("ANTHROPIC_BASE_URL", &url)
            .env("ANTHROPIC_API_KEY", format!("test-{}", "key"))
            .output()
            .unwrap()
    };
    // Each stub response reports 100 tokens of context.
    let out = dizzi(&["-p", "say hi", "--nap-at", "100"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("nap at 100 ·"), "{stderr}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("napping") && stdout.contains("napped; continuing"),
        "{stdout}"
    );

    let out = dizzi(&["--resume", "-p", "again", "--no-nap"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("nap off"));

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 4);
    let msgs = |i: usize| seen[i].1["messages"].as_array().unwrap().clone();
    let ask = msgs(1).last().unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        ask.contains("dizzi nap: this conversation has reached 100 tokens"),
        "{ask}"
    );
    // After the nap: the wake, then the header.
    let fresh = msgs(2);
    assert_eq!(fresh.len(), 2);
    let wake = fresh[0]["content"][0]["text"].as_str().unwrap();
    assert!(
        wake.contains("CHECKPOINT: echo hi ran") && wake.contains("say hi"),
        "{wake}"
    );
    // The resume extends the conversation after the nap, byte for byte.
    let (before, after) = (msgs(2), msgs(3));
    assert_eq!(
        serde_json::to_string(&after[..before.len()]).unwrap(),
        serde_json::to_string(&before).unwrap()
    );
    assert_eq!(after[before.len()]["content"][0]["text"], "Said hi.");
    assert_eq!(after[before.len() + 1]["content"], "again");
}

#[test]
fn the_humans_own_instructions_and_the_repos_go_in_the_system_prompt() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("h");
    let claude = tmp.path().join("cc");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&claude).unwrap();
    fs::write(tmp.path().join("soul.md"), "Say it once.").unwrap();
    fs::write(
        claude.join("CLAUDE.md"),
        "Never use the em dash.\n@../soul.md\n",
    )
    .unwrap();
    fs::write(tmp.path().join("AGENTS.md"), "Run make test.").unwrap();
    let (url, seen) = stub(vec![reply(
        "end_turn",
        json!([{"type": "text", "text": "ok"}]),
    )]);
    let out = Command::new(dizzi_bin())
        .env("DIZZI_AUTOSTART", "off")
        .args([
            "run",
            "--no-sandbox",
            "--no-daemon",
            "--no-review",
            "-p",
            "hi",
        ])
        .current_dir(tmp.path())
        .env("DIZZI_HOME", &home)
        .env("CLAUDE_CONFIG_DIR", &claude)
        .env("ANTHROPIC_BASE_URL", &url)
        .env("ANTHROPIC_API_KEY", format!("test-{}", "key"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("instructions: ") && stderr.contains("CLAUDE.md (+1 included), AGENTS.md"),
        "{stderr}"
    );
    let seen = seen.lock().unwrap();
    let system = seen[0].1["system"][0]["text"].as_str().unwrap().to_string();
    let user = system
        .find("Never use the em dash.\nSay it once.")
        .expect(&system);
    let repo = system.find("Run make test.").expect(&system);
    assert!(user < repo, "{system}");
}

fn sigint(pid: u32) {
    let ok = Command::new("kill")
        .args(["-INT", &pid.to_string()])
        .status()
        .unwrap()
        .success();
    assert!(ok, "kill -INT {pid}");
}

/// Waits until the stub has seen `n` requests, then a little longer, so the
/// tool call they asked for is running.
fn after_requests(seen: &Seen, n: usize) {
    let started = std::time::Instant::now();
    while seen.lock().unwrap().len() < n {
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    std::thread::sleep(std::time::Duration::from_millis(500));
}

fn sleep_call() -> Value {
    reply(
        "tool_use",
        json!([{"type": "tool_use", "id": "t1", "name": "bash",
            "input": {"command": "sleep 30", "timeout_secs": null, "full_output": null}}]),
    )
}

#[test]
fn ctrl_c_interrupts_the_turn_and_the_repl_goes_on() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("h");
    fs::create_dir_all(&home).unwrap();
    let (url, seen) = stub(vec![
        sleep_call(),
        reply(
            "end_turn",
            json!([{"type": "text", "text": "Next answer."}]),
        ),
    ]);
    let mut child = Command::new(dizzi_bin())
        .env("DIZZI_AUTOSTART", "off")
        .args(["run", "--no-sandbox", "--no-daemon"])
        .current_dir(tmp.path())
        .env("DIZZI_HOME", &home)
        .env("CLAUDE_CONFIG_DIR", &home)
        .env("ANTHROPIC_BASE_URL", &url)
        .env("ANTHROPIC_API_KEY", format!("test-{}", "key"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"wait a while\n").unwrap();
    after_requests(&seen, 1);
    let started = std::time::Instant::now();
    sigint(child.id());
    stdin.write_all(b"go on\n/exit\n").unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "the sleep was killed"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stdout.contains("dizzi: interrupted") && stdout.contains("Next answer."),
        "{stdout}"
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    let msgs = seen[1].1["messages"].as_array().unwrap();
    // prompt, header, the call, its killed result and the note, the next
    // prompt, header.
    let interrupted = &msgs[3]["content"];
    assert!(
        interrupted[0]["content"]
            .as_str()
            .unwrap()
            .contains("the human interrupted"),
        "{interrupted}"
    );
    assert!(interrupted[1]["text"]
        .as_str()
        .unwrap()
        .starts_with("[The human interrupted this turn."));
    assert_eq!(msgs[4]["content"], "go on");
}

#[test]
fn ctrl_c_ends_a_one_prompt_run_with_130_and_it_resumes() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("h");
    fs::create_dir_all(&home).unwrap();
    let (url, seen) = stub(vec![
        sleep_call(),
        reply("end_turn", json!([{"type": "text", "text": "Resumed."}])),
    ]);
    let dizzi = |args: &[&str]| {
        let mut c = Command::new(dizzi_bin());
        c.args(["run", "--no-sandbox", "--no-daemon"])
            .args(args)
            .current_dir(tmp.path())
            .env("DIZZI_HOME", &home)
            .env("CLAUDE_CONFIG_DIR", &home)
            .env("ANTHROPIC_BASE_URL", &url)
            .env("ANTHROPIC_API_KEY", format!("test-{}", "key"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        c
    };
    let child = dizzi(&["-p", "wait a while"]).spawn().unwrap();
    after_requests(&seen, 1);
    sigint(child.id());
    let out = child.wait_with_output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(130),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = dizzi(&["--resume", "-p", "go on"]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let seen = seen.lock().unwrap();
    let msgs = seen[1].1["messages"].as_array().unwrap();
    assert_eq!(msgs[4]["content"], "go on");
}
