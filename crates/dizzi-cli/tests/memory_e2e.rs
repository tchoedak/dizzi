//! End-to-end: real dizzid binary over its socket. A memory added by hand
//! surfaces in the context returned for a tool call that reads its file,
//! once per session, after a prediction error message when both apply, and
//! survives a daemon restart. Rejected, it stops surfacing. The memory
//! report counts those turns, the prompt after one, the recall checks and
//! the seeded-recall fixture.

use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use dizzi_client::DaemonClient;
use dizzi_contracts::{
    rpc, HookContext, ListMemories, Memory, MemoryRef, MemoryReport, MemoryReportRequest,
    NewMemory, Pong, ToolEnded,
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

fn call(
    repo: &Path,
    session: &str,
    id: &str,
    tool: &str,
    input: Value,
    outcome: &str,
) -> ToolEnded {
    ToolEnded {
        session_id: session.into(),
        prompt_id: Some("p1".into()),
        tool_use_id: id.into(),
        tool_name: tool.into(),
        tool_input: input,
        outcome: outcome.into(),
        exit_code: (outcome == "fail").then_some(1),
        output_tail: String::new(),
        duration_ms: Some(5),
        cwd: Some(repo.display().to_string()),
        transcript_path: None,
        host: None,
    }
}

#[test]
fn a_hand_added_memory_surfaces_over_the_socket() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/db.rs"), "pub fn migrate() {}\n").unwrap();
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
            "repo = {:?}\n[memory]\nwithhold_rate = 0.0\n",
            repo.display().to_string()
        ),
    )
    .unwrap();
    let file = repo.join("src/db.rs").display().to_string();

    let id = {
        let (_d, c) = start(&home);
        let m: Memory = c
            .call(
                rpc::MEMORY_ADD,
                &NewMemory {
                    cwd: repo.display().to_string(),
                    place: "path:src/*.rs".into(),
                    cue: None,
                    text: "Schema changes need a migration in migrate().".into(),
                    verifier: Some("contains:src/db.rs:fn migrate".into()),
                },
            )
            .unwrap();
        // The repo has no remote, so it is keyed by its root.
        assert_eq!(m.repo_id, repo.display().to_string());

        let ctx: HookContext = c
            .call(
                rpc::EPISODE_END,
                &call(&repo, "s1", "t1", "Read", json!({"file_path": file}), "ok"),
            )
            .unwrap();
        let block = ctx.context.unwrap();
        assert!(block.starts_with("dizzi memory"), "{block}");
        assert!(block.contains("Schema changes need a migration"), "{block}");
        assert!(block.contains(&m.id));

        let again: HookContext = c
            .call(
                rpc::EPISODE_END,
                &call(&repo, "s1", "t2", "Read", json!({"file_path": file}), "ok"),
            )
            .unwrap();
        assert_eq!(again.context, None, "once per session");
        m.id
    };

    {
        let (_d, c) = start(&home);
        let ms: Vec<Memory> = c
            .call(
                rpc::MEMORY_LIST,
                &ListMemories {
                    cwd: Some(repo.display().to_string()),
                    include_rejected: false,
                },
            )
            .unwrap();
        assert_eq!(ms.len(), 1);
        assert_eq!((ms[0].shown, ms[0].withheld), (1, 0));

        // A new session, after a call the episode loop also has something
        // to say about: both messages arrive, the episode's first.
        let transcript = tmp.path().join("t.jsonl");
        fs::write(
            &transcript,
            format!(
                "{}\n",
                json!({"type": "assistant", "message": {"content": [
                    {"type": "text", "text": "predict: passes"},
                    {"type": "tool_use", "id": "t3", "name": "Bash"}]}})
            ),
        )
        .unwrap();
        let mut t = call(
            &repo,
            "s2",
            "t3",
            "Bash",
            json!({"command": "python3 src/db.rs"}),
            "fail",
        );
        t.transcript_path = Some(transcript.display().to_string());
        let ctx: HookContext = c.call(rpc::EPISODE_END, &t).unwrap();
        let text = ctx.context.expect("survives a restart");
        let (episode, memory) = text.split_once("\n\ndizzi memory").expect(&text);
        assert!(episode.starts_with("dizzi prediction error"), "{text}");
        assert!(memory.contains("Schema changes"), "{text}");

        let rejected: Memory = c
            .call(rpc::MEMORY_REJECT, &MemoryRef { id: id.clone() })
            .unwrap();
        assert_eq!(rejected.state, "rejected");
        let ctx: HookContext = c
            .call(
                rpc::EPISODE_END,
                &call(&repo, "s3", "t4", "Read", json!({"file_path": file}), "ok"),
            )
            .unwrap();
        assert_eq!(ctx.context, None, "rejected memories never surface");
        let missing = c.call::<_, Memory>(
            rpc::MEMORY_GET,
            &MemoryRef {
                id: "m-none".into(),
            },
        );
        assert!(missing.is_err());

        // The human answers the s2 turn with a correction.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let at = dizzi_episodes::prompts::format_utc(now + 120).replace(' ', "T") + ":00Z";
        let mut text = fs::read_to_string(&transcript).unwrap();
        text.push_str(&format!(
            "{}\n",
            json!({"type": "user", "timestamp": at,
                   "message": {"content": "No, that broke the build"}})
        ));
        fs::write(&transcript, text).unwrap();
        let r: MemoryReport = c
            .call(rpc::MEMORY_REPORT, &MemoryReportRequest { since: 0 })
            .unwrap();
        assert_eq!((r.shown.turns, r.withheld.turns), (2, 0), "{r:?}");
        assert_eq!((r.shown.next_prompt, r.shown.corrected), (1, 1), "{r:?}");
        assert_eq!((r.recall_checks, r.recall_failed), (2, 0));
        assert_eq!((r.unjudged, r.sessions), (2, 2));
        assert_eq!(r.memories.len(), 1);
        assert_eq!(r.memories[0].state, "rejected");
        assert_eq!(r.seeded.error, None);
        assert_eq!(
            (r.seeded.expected, r.seeded.surfaced),
            (5, 5),
            "{:?}",
            r.seeded
        );
    }
}
