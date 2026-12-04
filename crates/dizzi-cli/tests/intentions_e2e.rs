//! End-to-end: real dizzid binary over its socket. A `later:` line in a
//! turn's final message becomes an intention that the next session in the
//! repo is shown at start, a place intention fires on the tool call that
//! reads its file, and `done:` closes one. It survives a restart. The judge
//! (a scripted command here) judges the other one done.

use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use dizzi_client::DaemonClient;
use dizzi_contracts::{
    rpc, HookContext, Intention, IntentionReport, IntentionReportRequest, JudgeReport,
    JudgeRequest, ListIntentions, Pong, SessionStarted, StopDecision, StopRequested, ToolEnded,
};
use serde_json::json;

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

fn session_start(c: &DaemonClient, repo: &Path, session: &str) -> String {
    let h: HookContext = c
        .call(
            rpc::SESSION_START,
            &SessionStarted {
                session_id: session.into(),
                cwd: Some(repo.display().to_string()),
            },
        )
        .unwrap();
    h.context.unwrap_or_default()
}

fn stop(c: &DaemonClient, repo: &Path, session: &str, msg: &str) {
    let _: StopDecision = c
        .call(
            rpc::SESSION_STOP,
            &StopRequested {
                session_id: session.into(),
                prompt_id: Some("p1".into()),
                stop_hook_active: false,
                last_message: Some(msg.into()),
                cwd: Some(repo.display().to_string()),
            },
        )
        .unwrap();
}

/// Judges the intention about the flag done, found by its text in the
/// instructions; the other one is asked about but not answered.
const JUDGE: &str = r#"id=$(grep 'document the new flag' "$DIZZI_JUDGE_INSTRUCTIONS" | grep -o 'i-[0-9a-f]\{6\}' | head -n 1)
[ -n "$id" ] || exit 7
printf '{"judgments": [{"intention": "%s", "judgment": "done", "why": "the guide mentions it"}]}' "$id" > "$DIZZI_JUDGE_RESULT""#;

#[test]
fn a_later_line_reaches_the_next_session_over_the_socket() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join("docs")).unwrap();
    fs::write(repo.join("docs/guide.md"), "# Guide\n").unwrap();
    let ok = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .unwrap()
        .success();
    assert!(ok);
    let repo = fs::canonicalize(&repo).unwrap();
    let home = tmp.path().join("h");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        format!(
            "repo = {:?}\n[memory]\nsleep = false\n[prediction]\npredictions = false\n[intentions]\nwithhold_rate = 0.0\n[intentions.judge_agent]\nkind = \"command\"\nargv = [\"sh\", \"-c\", {:?}]\n",
            repo.display().to_string(),
            JUDGE
        ),
    )
    .unwrap();

    {
        let (_d, c) = start(&home);
        let ctx = session_start(&c, &repo, "s1");
        assert!(ctx.contains("`later: <action>`"), "{ctx}");
        stop(
            &c,
            &repo,
            "s1",
            "Shipped the parser.\nlater: rerun the fuzz suite\nlater at path:docs/*.md: document the new flag",
        );
    }

    let (_d, c) = start(&home);
    let ctx = session_start(&c, &repo, "s2");
    assert!(ctx.contains("next session] rerun the fuzz suite"), "{ctx}");
    assert!(!ctx.contains("document the new flag"), "{ctx}");
    let read = ToolEnded {
        session_id: "s2".into(),
        prompt_id: Some("p1".into()),
        tool_use_id: "t1".into(),
        tool_name: "Read".into(),
        tool_input: json!({ "file_path": repo.join("docs/guide.md").display().to_string() }),
        outcome: "ok".into(),
        exit_code: Some(0),
        output_tail: String::new(),
        duration_ms: Some(1),
        cwd: Some(repo.display().to_string()),
        transcript_path: None,
        host: None,
    };
    let h: HookContext = c.call(rpc::EPISODE_END, &read).unwrap();
    let block = h.context.unwrap();
    assert!(block.contains("document the new flag"), "{block}");

    let open: Vec<Intention> = c
        .call(
            rpc::INTENTION_LIST,
            &ListIntentions {
                cwd: Some(repo.display().to_string()),
                all: false,
            },
        )
        .unwrap();
    assert_eq!(open.len(), 2);
    let fuzz = open.iter().find(|i| i.text.contains("fuzz")).unwrap();
    stop(
        &c,
        &repo,
        "s2",
        &format!("Ran it, all green.\ndone: {}", fuzz.id),
    );

    let r: IntentionReport = c
        .call(rpc::INTENTION_REPORT, &IntentionReportRequest { since: 0 })
        .unwrap();
    assert_eq!((r.shown.created, r.shown.fired, r.shown.done), (2, 2, 1));
    assert_eq!((r.firings, r.sessions_fired), (2, 1));

    let j: JudgeReport = c
        .call(rpc::INTENTION_JUDGE, &JudgeRequest { dry_run: false })
        .unwrap();
    assert!(j.errors.is_empty(), "{j:?}");
    assert_eq!((j.repos, j.asked, j.judged.len()), (1, 2, 1), "{j:?}");
    let all: Vec<Intention> = c
        .call(
            rpc::INTENTION_LIST,
            &ListIntentions {
                cwd: None,
                all: true,
            },
        )
        .unwrap();
    let flag = all.iter().find(|i| i.text.contains("flag")).unwrap();
    let fuzz = all.iter().find(|i| i.text.contains("fuzz")).unwrap();
    // The judge closed the flag one; the fuzz one was closed by `done:`.
    assert_eq!(j.judged[0].id, flag.id);
    assert_eq!(
        (flag.judgment.as_deref(), flag.state.as_str()),
        (Some("done"), "done")
    );
    assert_eq!(
        (fuzz.judgment.as_deref(), fuzz.state.as_str()),
        (None, "done")
    );
}
