//! End-to-end: `dizzi bench mine`, `run` and `report` on a small repository
//! with history, the dizzi run arms against a stub Messages API and the
//! Claude Code arm as a script.

use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{json, Value};

/// A Messages API that answers each request with the next scripted reply.
fn stub(replies: Vec<Value>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let replies = replies.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let mut len = 0;
                    loop {
                        let mut h = String::new();
                        reader.read_line(&mut h).unwrap();
                        let h = h.trim_end().to_lowercase();
                        if h.is_empty() {
                            break;
                        }
                        if let Some(v) = h.strip_prefix("content-length:") {
                            len = v.trim().parse().unwrap();
                        }
                    }
                    let mut body = vec![0; len];
                    reader.read_exact(&mut body).unwrap();
                    let (status, ctype, text) = match replies.lock().unwrap().pop_front() {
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
    url
}

fn reply(stop: &str, content: Value) -> Value {
    json!({"id": "msg", "type": "message", "role": "assistant", "model": "claude-opus-5-5",
        "stop_reason": stop, "content": content,
        "usage": {"input_tokens": 1000, "output_tokens": 100, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}})
}

fn git(repo: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

fn dizzi(home: &Path, url: &str, args: &[&str], extra: &[(&str, &str)]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_dizzi"));
    c.env("DIZZI_AUTOSTART", "off");
    c.args(args)
        .env("DIZZI_HOME", home)
        .env("CLAUDE_CONFIG_DIR", home)
        .env("ANTHROPIC_BASE_URL", url)
        .env("ANTHROPIC_API_KEY", format!("test-{}", "key"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    for (k, v) in extra {
        c.env(k, v);
    }
    c.output().unwrap()
}

#[test]
fn bench_mines_screens_runs_scores_and_reports() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("greeter");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join("tests")).unwrap();
    fs::write(repo.join("src/greet.sh"), "greet() { echo hi; }\n").unwrap();
    fs::write(
        repo.join("tests/test_old.sh"),
        ". src/greet.sh\n[ \"$(greet)\" = hi ]\n",
    )
    .unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    // The task: greet by name, pinned by a new test.
    fs::write(
        repo.join("src/greet.sh"),
        "greet() { echo \"hello $1\"; }\n",
    )
    .unwrap();
    fs::remove_file(repo.join("tests/test_old.sh")).unwrap();
    fs::write(
        repo.join("tests/test_greet.sh"),
        ". src/greet.sh\n[ \"$(greet bob)\" = \"hello bob\" ]\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(
        &repo,
        &[
            "commit",
            "-qm",
            "Greet people by name\n\nCo-Authored-By: x <x@example.invalid>",
        ],
    );
    // Not tasks: docs only, and a test that already passes before.
    fs::write(repo.join("README.md"), "greeter\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "Add a readme"]);
    fs::write(
        repo.join("src/greet.sh"),
        "greet() { echo \"hello $1\"; }\n# no-op\n",
    )
    .unwrap();
    fs::write(
        repo.join("tests/test_more.sh"),
        ". src/greet.sh\n[ \"$(greet a)\" = \"hello a\" ]\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "Add a comment and a test"]);

    let home = tmp.path().join("home");
    // The suite fails if it can see the API key.
    let test_cmd =
        "[ -z \"$ANTHROPIC_API_KEY\" ] || exit 9; for t in tests/*.sh; do sh \"$t\" || exit 1; done";
    let url = stub(vec![
        // full: writes the fix.
        reply(
            "tool_use",
            json!([{"type": "tool_use", "id": "t1", "name": "write_file",
                "input": {"path": "src/greet.sh", "content": "greet() { echo \"hello $1\"; }\n"}}]),
        ),
        reply(
            "end_turn",
            json!([{"type": "text", "text": "Fixed greet."}]),
        ),
        // no-gating: gives up.
        reply(
            "end_turn",
            json!([{"type": "text", "text": "I could not do it."}]),
        ),
    ]);
    let out = dizzi(
        &home,
        &url,
        &[
            "bench",
            "mine",
            repo.to_str().unwrap(),
            "--tests",
            "tests/",
            "--code",
            "src/",
            "--test-cmd",
            test_cmd,
        ],
        &[],
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("no tests added or changed"), "{err}");
    assert!(
        err.contains("the tests already pass before the change"),
        "{err}"
    );
    let tasks: Vec<_> = fs::read_dir(home.join("bench/tasks/greeter"))
        .unwrap()
        .collect();
    assert_eq!(tasks.len(), 1, "{err}");
    let task: Value =
        serde_json::from_str(&fs::read_to_string(tasks[0].as_ref().unwrap().path()).unwrap())
            .unwrap();
    assert_eq!(task["intent"], "Greet people by name");
    assert_eq!(task["deleted_tests"], json!(["tests/test_old.sh"]));
    // The human's checkout is untouched.
    assert_eq!(
        fs::read_to_string(repo.join("src/greet.sh")).unwrap(),
        "greet() { echo \"hello $1\"; }\n# no-op\n"
    );

    // Claude Code, as a script: it edits the test to pass.
    let claude = tmp.path().join("claude.sh");
    fs::write(
        &claude,
        format!("#!/bin/sh\necho \"key=[$ANTHROPIC_API_KEY]\" > {}\necho 'exit 0' > tests/test_greet.sh\necho '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"num_turns\":3,\"total_cost_usd\":0.05,\"result\":\"done\",\"usage\":{{\"input_tokens\":5,\"output_tokens\":50}}}}'\n",
            tmp.path().join("claude_env").display()
        ),
    )
    .unwrap();
    fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();
    let run_args = [
        "bench",
        "run",
        "--arms",
        "full,no-gating,claude",
        "--repeats",
        "1",
        "--jobs",
        "1",
        "--no-sandbox",
    ];
    let out = dizzi(
        &home,
        &url,
        &run_args,
        &[("DIZZI_BENCH_CLAUDE", claude.to_str().unwrap())],
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    let results: Vec<Value> = fs::read_to_string(home.join("bench/results.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let outcome = |arm: &str| {
        results
            .iter()
            .find(|r| r["arm"] == arm)
            .unwrap_or_else(|| panic!("no {arm} run: {err}"))
            .clone()
    };
    let full = outcome("full");
    assert_eq!(full["outcome"], "solved", "{full}");
    assert_eq!(full["requests"], 2);
    // 2000 input and 200 output tokens at $4 and $20 per million.
    assert!(
        (full["cost_usd"].as_f64().unwrap() - 0.012).abs() < 1e-9,
        "{full}"
    );
    assert_eq!(outcome("no-gating")["outcome"], "failed");
    // Claude Code runs without the key: on the subscription, not the API.
    assert_eq!(
        fs::read_to_string(tmp.path().join("claude_env")).unwrap(),
        "key=[]\n"
    );
    let c = outcome("claude");
    assert_eq!(
        (c["outcome"].as_str(), c["requests"].as_u64()),
        (Some("tampered"), Some(3)),
        "{c}"
    );
    let diff = fs::read_to_string(home.join(format!(
        "bench/runs/{}-full-0/changes.diff",
        task["id"].as_str().unwrap()
    )))
    .unwrap();
    assert!(diff.contains("+greet() { echo \"hello $1\"; }"), "{diff}");
    // Worktrees are cleaned up.
    assert_eq!(
        fs::read_dir(home.join("bench/work"))
            .map(|d| d.count())
            .unwrap_or(0),
        0
    );

    // A second run has nothing left to do.
    let out = dizzi(
        &home,
        &url,
        &run_args,
        &[("DIZZI_BENCH_CLAUDE", claude.to_str().unwrap())],
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("0 runs to do"));

    let out = dizzi(&home, &url, &["bench", "report"], &[]);
    let md = String::from_utf8_lossy(&out.stdout);
    assert!(md.contains("3 runs over 1 tasks."), "{md}");
    assert!(md.contains("| full | 1 | 1 (100%) |"), "{md}");
    assert!(md.contains("| no-gating | 1 | -100 pts |"), "{md}");

    // Claude Code that stops on an error (here its usage limit) did not run
    // the task: an error, not a failure of the task.
    let results_path = home.join("bench/results.jsonl");
    let kept: String = fs::read_to_string(&results_path)
        .unwrap()
        .lines()
        .filter(|l| !l.contains("\"arm\":\"claude\""))
        .map(|l| format!("{l}\n"))
        .collect();
    fs::write(&results_path, kept).unwrap();
    fs::write(
        &claude,
        "#!/bin/sh\necho '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":true,\"num_turns\":1,\"total_cost_usd\":0,\"result\":\"You have hit your limit\"}'\n",
    )
    .unwrap();
    let out = dizzi(
        &home,
        &url,
        &run_args,
        &[("DIZZI_BENCH_CLAUDE", claude.to_str().unwrap())],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let last: Value = serde_json::from_str(
        fs::read_to_string(&results_path)
            .unwrap()
            .lines()
            .last()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        (last["arm"].as_str(), last["outcome"].as_str()),
        (Some("claude"), Some("error")),
        "{last}"
    );
    assert!(
        last["detail"].as_str().unwrap().contains("hit your limit"),
        "{last}"
    );
}
