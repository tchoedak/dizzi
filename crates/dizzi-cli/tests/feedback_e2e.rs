//! End-to-end: real dizzid binary, real git repo with a bare remote, stub
//! fixer script. Covers the resolved path, the leak gate, and outbox ingest.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use dizzi_client::DaemonClient;
use dizzi_contracts::{
    rpc, CreateFeedbackResult, FeedbackAnchor, FeedbackNote, FeedbackSource, FeedbackStatus,
    GetFeedback, NewFeedback, Pong,
};

/// A line long enough for the leak gate, present only in the session.
const PRIVATE_LINE: &str =
    "proprietary strategy: rebalance hedges when the basis spread exceeds threshold";

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

struct Env {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    remote: PathBuf,
    transcript: PathBuf,
}

/// Repo with one commit pushed to a bare remote, plus a stub fixer.
fn setup(fixer_body: &str) -> Env {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let remote = root.join("remote.git");
    let repo = root.join("repo");
    let home = root.join("h");
    fs::create_dir_all(&repo).unwrap();
    git(
        root,
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            remote.to_str().unwrap(),
        ],
    );
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("README.md"), "dizzi test repo\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    git(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&repo, &["push", "-q", "-u", "origin", "main"]);

    let fixer = root.join("fixer.sh");
    fs::write(
        &fixer,
        format!(
            "#!/bin/sh\nset -e\ngit() {{ command git -c user.name=fixer -c user.email=f@example.invalid \"$@\"; }}\n{fixer_body}\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&fixer, fs::Permissions::from_mode(0o755)).unwrap();

    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        format!(
            "repo = {:?}\ndebounce_secs = 0\ndraft_pr = false\nfixer_timeout_secs = 60\n[fixer]\nkind = \"command\"\nargv = [{:?}]\n",
            repo.display().to_string(),
            fixer.display().to_string()
        ),
    )
    .unwrap();

    let transcript = root.join("session.jsonl");
    let lines = [
        serde_json::json!({"type":"user","uuid":"u1","message":{"content":"earlier prompt"}}),
        serde_json::json!({"type":"user","uuid":"u2","message":{"content":"run the backtest"}}),
        serde_json::json!({"type":"assistant","uuid":"a2","message":{"content":[
            {"type":"tool_use","name":"Bash","input":{"command":"cat strategy.txt"}}]}}),
        serde_json::json!({"type":"user","uuid":"r2","message":{"content":[
            {"type":"tool_result","content": PRIVATE_LINE}]}}),
    ];
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    fs::write(&transcript, text).unwrap();

    Env {
        home,
        remote,
        transcript,
        _tmp: tmp,
    }
}

fn start(env: &Env) -> (Daemon, DaemonClient) {
    let child = Command::new(env!("CARGO_BIN_EXE_dizzi"))
        .arg("daemon")
        .env("DIZZI_HOME", &env.home)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let daemon = Daemon(child);
    let client = DaemonClient::new(env.home.join("dizzid.sock"));
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if client
            .call::<_, Pong>(rpc::PING, &serde_json::json!({}))
            .is_ok()
        {
            return (daemon, client);
        }
        assert!(Instant::now() < deadline, "dizzid did not start");
        thread::sleep(Duration::from_millis(100));
    }
}

fn new_note(env: &Env, comment: &str) -> NewFeedback {
    NewFeedback {
        comment: comment.into(),
        anchor: FeedbackAnchor::ClaudeTranscript {
            transcript_path: env.transcript.display().to_string(),
            session_id: "sess-1".into(),
            turns_back: 1,
        },
        cwd: Some("/work".into()),
        source: FeedbackSource::Cli,
    }
}

fn wait_terminal(client: &DaemonClient, id: &str) -> FeedbackNote {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let n: FeedbackNote = client
            .call(rpc::FEEDBACK_GET, &GetFeedback { id: id.into() })
            .unwrap();
        if n.status.is_terminal() {
            return n;
        }
        assert!(Instant::now() < deadline, "note stuck in {:?}", n.status);
        thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn note_becomes_a_pushed_branch() {
    let env = setup(
        r#"grep -q "backtest" "$DIZZI_BRIEF"
echo "fixed" > fix.txt
git add fix.txt
git commit -q -m "Ask fewer questions in low-stakes repos"
printf '{"status":"resolved","reply":"added fix.txt; ran nothing"}' > "$DIZZI_RESULT""#,
    );
    let (_d, client) = start(&env);
    let res: CreateFeedbackResult = client
        .call(
            rpc::FEEDBACK_CREATE,
            &new_note(&env, "Too many questions here"),
        )
        .unwrap();
    assert_eq!(
        res.note.anchored_entries, 3,
        "last turn: prompt, tool call, result"
    );
    assert!(res.warnings.is_empty(), "{:?}", res.warnings);

    let n = wait_terminal(&client, &res.note.id);
    assert_eq!(n.status, FeedbackStatus::Resolved, "reply: {:?}", n.reply);
    let branch = n.branch.clone().unwrap();
    assert!(branch.starts_with(&format!("feedback/{}-too-many-questions", n.id)));
    let remote_heads = git(&env.remote, &["branch", "--list"]);
    assert!(remote_heads.contains(&branch), "remote: {remote_heads}");
    assert!(n.reply.unwrap().contains("added fix.txt"));

    // The brief stays local, with private session content, outside the repo.
    let brief = fs::read_to_string(env.home.join("feedback").join(&n.id).join("brief.md")).unwrap();
    assert!(brief.contains(PRIVATE_LINE));
    let pushed = git(&env.remote, &["log", "--all", "-p"]);
    assert!(!pushed.contains("backtest") && !pushed.contains(PRIVATE_LINE));
}

#[test]
fn leak_gate_blocks_verbatim_session_content() {
    let env = setup(
        r#"grep "proprietary strategy" "$DIZZI_BRIEF" > leaked.txt
git add leaked.txt
git commit -q -m "add fixture"
printf '{"status":"resolved","reply":"added fixture"}' > "$DIZZI_RESULT""#,
    );
    let (_d, client) = start(&env);
    let res: CreateFeedbackResult = client
        .call(rpc::FEEDBACK_CREATE, &new_note(&env, "leaky fix"))
        .unwrap();
    let n = wait_terminal(&client, &res.note.id);
    assert_eq!(n.status, FeedbackStatus::NeedsHuman);
    assert!(n
        .reply
        .as_deref()
        .unwrap()
        .contains("leak gate blocked the push"));
    let remote_heads = git(&env.remote, &["branch", "--list"]);
    assert!(
        !remote_heads.contains("feedback/"),
        "nothing pushed: {remote_heads}"
    );
}

#[test]
fn resolved_without_commits_and_missing_result_need_a_human() {
    let env = setup(r#"printf '{"status":"resolved","reply":"done"}' > "$DIZZI_RESULT""#);
    let (_d, client) = start(&env);
    let res: CreateFeedbackResult = client
        .call(rpc::FEEDBACK_CREATE, &new_note(&env, "claims too much"))
        .unwrap();
    let n = wait_terminal(&client, &res.note.id);
    assert_eq!(n.status, FeedbackStatus::NeedsHuman);
    assert!(n.reply.unwrap().contains("made no commits"));
}

#[test]
fn outbox_notes_are_ingested_at_startup() {
    let env =
        setup(r#"printf '{"status":"wontfix","reply":"working as intended"}' > "$DIZZI_RESULT""#);
    let outbox = env.home.join("outbox");
    fs::create_dir_all(&outbox).unwrap();
    fs::write(
        outbox.join("1-1.json"),
        serde_json::to_string(&new_note(&env, "saved while offline")).unwrap(),
    )
    .unwrap();
    fs::write(outbox.join("2-1.json"), "{not json").unwrap();
    let (_d, client) = start(&env);
    let all: Vec<FeedbackNote> = client
        .call(
            rpc::FEEDBACK_LIST,
            &dizzi_contracts::ListFeedback {
                include_closed: true,
            },
        )
        .unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].comment, "saved while offline");
    assert!(
        outbox.join("2-1.json.bad").exists(),
        "bad file kept, not deleted"
    );
    let n = wait_terminal(&client, &all[0].id);
    assert_eq!(n.status, FeedbackStatus::Wontfix);
}
