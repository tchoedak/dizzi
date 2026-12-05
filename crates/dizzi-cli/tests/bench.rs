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

/// A Chat Completions stub: `GET /models` with a model list, each POST with
/// the next scripted reply as one server-sent chunk.
fn chat_stub(models: &[&str], replies: Vec<Value>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let models = json!({"object": "list",
        "data": models.iter().map(|m| json!({"id": m})).collect::<Vec<_>>()})
    .to_string();
    let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let replies = replies.clone();
            let models = models.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut request = String::new();
                    if reader.read_line(&mut request).unwrap_or(0) == 0 {
                        return;
                    }
                    let get = request.starts_with("GET");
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
                    let (status, ctype, text) = if get {
                        ("200 OK", "application/json", models.clone())
                    } else {
                        match replies.lock().unwrap().pop_front() {
                            Some(r) => (
                                "200 OK",
                                "text/event-stream",
                                format!("data: {r}\n\ndata: [DONE]\n\n"),
                            ),
                            None => (
                                "400 Bad Request",
                                "application/json",
                                json!({"error": {"message": "script ran out"}}).to_string(),
                            ),
                        }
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

/// A Chat Completions chunk with the model the Chat arm's transcript will
/// name. Usage rides in the chunk with the finish reason, one request one
/// POST, 2000 prompt and 200 completion tokens each request.
fn chat_reply(kind: &str, payload: Value, finish: Option<&str>) -> Value {
    let mut delta = json!({});
    match kind {
        "tool" => {
            delta["tool_calls"] = json!([{"index": 0, "type": "function",
                "id": "call_a", "function": {"name": payload["name"], "arguments": payload["arguments"].to_string()}}]);
        }
        "text" => {
            delta["content"] = payload["text"].clone();
        }
        _ => {}
    }
    let mut c = json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "model": "glm-5.3-flash",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]});
    if finish.is_some() {
        // 20k prompt and 2k completion tokens a request, priced at $0.15 and
        // $0.50 a million: $0.004 a request.
        c["usage"] = json!({"prompt_tokens": 20000,
            "prompt_tokens_details": {"cached_tokens": 0}, "completion_tokens": 2000});
    }
    c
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

fn dizzi(home: &Path, url: &str, args: &[String], extra: &[(&str, &str)]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_dizzi"));
    c.env("DIZZI_AUTOSTART", "off");
    c.args(args.iter().map(|s| s.as_str()).collect::<Vec<_>>())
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
            "bench".to_string(),
            "mine".to_string(),
            repo.to_str().unwrap().to_string(),
            "--tests".to_string(),
            "tests/".to_string(),
            "--code".to_string(),
            "src/".to_string(),
            "--test-cmd".to_string(),
            test_cmd.to_string(),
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
    let run_args: Vec<String> = [
        "bench",
        "run",
        "--arms",
        "full,no-gating,claude",
        "--repeats",
        "1",
        "--jobs",
        "1",
        "--no-sandbox",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    // Everything but the Claude Code arm: the Chat stub cannot serve the
    // Messages API, and the claude arm would call the claude script.
    let mut chat_args: Vec<String> = Vec::new();
    let mut args = run_args.iter();
    while let Some(a) = args.next() {
        if a == "--arms" {
            args.next(); // the arm list, replaced
            chat_args.push("--arms".into());
            chat_args.push("full,no-gating".into());
        } else {
            chat_args.push(a.clone());
        }
    }
    chat_args.push("--model".into());
    chat_args.push("ollama:glm-5.3-flash".into());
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
        "bench/runs/claude-opus-5-5-{}-full-0/changes.diff",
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

    let out = dizzi(
        &home,
        &url,
        &["bench".to_string(), "report".to_string()],
        &[],
    );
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

    // A second model's sweep has its own runs, keyed by model, and its own
    // tables in the report. The Chat host is the test's stub, so the bench
    // preflight sees a providers.toml entry pointing at it. Its `data`
    // must include the model the sweep names. The stub's Chat script
    // mirrors the Messages one: a tool call, then an answer for `full`,
    // and a give-up for `no-gating`.
    let chat_url = chat_stub(
        &["glm-5.3-flash"],
        vec![
            chat_reply(
                "tool",
                json!({"name": "write_file",
                       "arguments": {"path": "src/greet.sh",
                                     "content": "greet() { echo \"hello $1\"; }\n"}}),
                Some("tool_calls"),
            ),
            chat_reply("text", json!({"text": "Fixed greet."}), Some("stop")),
            chat_reply("text", json!({"text": "I could not do it."}), Some("stop")),
        ],
    );
    fs::write(
        home.join("providers.toml"),
        format!(
            "[ollama]\nbase_url = {chat_url:?}\nfree = false\nreasoning_effort = true\n\
             [ollama.prices.\"glm-5.3-flash\"]\ninput = 0.15\noutput = 0.5\ncache_read = 0.03\n"
        ),
    )
    .unwrap();
    // The host's key lives in its own file (never the TOML), so the sweep
    // seeds each run home with it.
    fs::write(home.join("ollama-key"), "test-stub-key\n").unwrap();
    let out = dizzi(
        &home,
        &chat_url,
        &chat_args,
        &[
            ("DIZZI_BENCH_CLAUDE", claude.to_str().unwrap()),
            ("DIZZI_BENCH_STUB_MODELS", "local-x,glm-5.3-flash"),
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The run's seeded key is private, like the real key file: the run dir
    // is other-readable where its key never is.
    {
        use std::os::unix::fs::PermissionsExt;
        let run_home = home
            .join("bench/runs")
            .read_dir()
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("ollama:"))
            })
            .unwrap()
            .join("home");
        let mode = fs::metadata(run_home.join("ollama-key"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "the run's key file mode");
    }
    let results2: Vec<Value> = fs::read_to_string(&results_path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    // The Anthropic model's runs are still there, the Chat model's are new.
    assert_eq!(
        results2
            .iter()
            .filter(|r| r["model"] == "claude-opus-5-5")
            .count(),
        results.len()
    );
    assert_eq!(
        results2
            .iter()
            .filter(|r| r["model"] == "ollama:glm-5.3-flash")
            .count(),
        2, // full and no-gating, one task, one repeat
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The Chat model's cost comes from the prices table, not the Claude
    // built-ins. The full run gets 2 requests (a tool call and the
    // answer), 20k prompt and 2k completion tokens each: 0.02 + 0.004
    // + 0.004 = 0.028 a request, 0.056 together.
    let g = results2
        .iter()
        .find(|r| r["model"] == "ollama:glm-5.3-flash" && r["arm"] == "full")
        .unwrap_or_else(|| panic!("no glm full run: {results2:?}"));
    assert_eq!(g["outcome"], "solved", "{g}");
    assert_eq!(g["requests"], 2, "{g}");
    let want = 2.0 * (20000.0 * 0.15 / 1e6 + 2000.0 * 0.50 / 1e6);
    let cost = g["cost_usd"].as_f64().unwrap_or(-1.0);
    assert!((cost - want).abs() < 1e-9, "cost {cost} want {want}: {g}",);
    // A rerun is also satisfied by the second model's runs, with no new
    // stub: the preflight reads the same providers.toml.
    let out = dizzi(
        &home,
        &chat_url,
        &chat_args,
        &[
            ("DIZZI_BENCH_CLAUDE", claude.to_str().unwrap()),
            ("DIZZI_BENCH_STUB_MODELS", "local-x,glm-5.3-flash"),
        ],
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("0 runs to do") || err.contains("the bench budget"),
        "rerun: {err}"
    );

    let out = dizzi(
        &home,
        &url,
        &["bench".to_string(), "report".to_string()],
        &[],
    );
    let md = String::from_utf8_lossy(&out.stdout);
    assert!(md.contains("## Model `ollama:glm-5.3-flash`"), "{md}");
    assert!(md.contains("## Model `claude-opus-5-5`"), "{md}");
    // The GLM table is GLM against GLM, not against the Opus runs: its
    // no-gating run gave up after one request where full used two.
    assert!(
        md.contains("| no-gating | 1 | -100 pts | -0.004 $ |"),
        "{md}"
    );
}

#[test]
fn a_model_or_task_name_with_a_path_in_it_is_refused_before_any_run() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    // An existing directory outside the bench root, so a traversal would
    // delete it: the refusal, not the deletion, is what the test asks for.
    let victim = tmp.path().join("victim");
    fs::create_dir_all(&victim).unwrap();
    let url = stub(vec![]);
    let mut run_args: Vec<String> = ["bench", "run", "--arms", "full", "--repeats", "1"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    run_args.push("--no-sandbox".into());
    // `--model ../../victim` is two dirs up of the bench root; the path
    // form is refused before any run starts.
    run_args.push("--model".into());
    run_args.push("../victim".into());
    let out = dizzi(&home, &url, &run_args, &[]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "the traversal ran: {err}");
    assert!(
        err.contains("holds a path separator") || err.contains("is a relative path name"),
        "{err}"
    );
    assert!(victim.exists(), "the outside directory was removed");
}
