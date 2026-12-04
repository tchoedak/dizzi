//! End-to-end: real dizzid binary over its socket. A session edits code,
//! tries to stop, is gated, runs a failing then a passing check, and is let
//! through. Episodes survive a daemon restart.

use std::fs;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use dizzi_client::DaemonClient;
use dizzi_contracts::{
    rpc, Episode, GateReport, GateReportRequest, HookContext, ListEpisodes, Pong, SessionStarted,
    StopDecision, StopRequested, ToolEnded,
};
use serde_json::{json, Value};

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

fn start(home: &std::path::Path) -> (Daemon, DaemonClient) {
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

fn ended(id: &str, tool: &str, input: Value, outcome: &str, output: &str) -> ToolEnded {
    ToolEnded {
        session_id: "s1".into(),
        prompt_id: Some("p1".into()),
        tool_use_id: id.into(),
        tool_name: tool.into(),
        tool_input: input,
        outcome: outcome.into(),
        exit_code: (outcome == "fail").then_some(1),
        output_tail: output.into(),
        duration_ms: Some(10),
        cwd: Some("/work".into()),
        transcript_path: None,
        host: None,
    }
}

fn stop(c: &DaemonClient, active: bool) -> Option<String> {
    c.call::<_, StopDecision>(
        rpc::SESSION_STOP,
        &StopRequested {
            session_id: "s1".into(),
            prompt_id: Some("p1".into()),
            stop_hook_active: active,
            last_message: Some("Done.".into()),
            cwd: None,
        },
    )
    .unwrap()
    .block_reason
}

fn end(c: &DaemonClient, t: ToolEnded) -> HookContext {
    c.call(rpc::EPISODE_END, &t).unwrap()
}

#[test]
fn evidence_gate_over_the_socket_and_episodes_persist() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    let home = tmp.path().join("h");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        format!("repo = {:?}\n", repo.display().to_string()),
    )
    .unwrap();

    {
        let (_d, c) = start(&home);
        let ctx: HookContext = c
            .call(
                rpc::SESSION_START,
                &SessionStarted {
                    session_id: "s1".into(),
                    cwd: None,
                },
            )
            .unwrap();
        assert!(ctx.context.unwrap().contains("predict:"));

        end(
            &c,
            ended("t1", "Read", json!({"file_path": "src/a.rs"}), "ok", ""),
        );
        assert_eq!(stop(&c, false), None, "no edits yet");
        end(
            &c,
            ended("t2", "Edit", json!({"file_path": "src/a.rs"}), "ok", ""),
        );
        let reason = stop(&c, false).expect("unverified edit is gated");
        assert!(reason.contains("say explicitly that the change is unverified"));
        assert_eq!(stop(&c, true), None, "never blocks twice");

        end(
            &c,
            ended(
                "t3",
                "Bash",
                json!({"command": "cargo test"}),
                "fail",
                "1 failed",
            ),
        );
        assert!(stop(&c, false).is_some(), "a failing check is not evidence");
        end(
            &c,
            ended(
                "t4",
                "Bash",
                json!({"command": "rtk cargo test"}),
                "ok",
                "4 passed",
            ),
        );
        assert_eq!(stop(&c, false), None);
    }

    // A restarted daemon still has the episodes and the turn's evidence.
    let (_d, c) = start(&home);
    let eps: Vec<Episode> = c
        .call(
            rpc::EPISODE_LIST,
            &ListEpisodes {
                session_id: Some("s1".into()),
                limit: 10,
            },
        )
        .unwrap();
    let kinds: Vec<_> = eps
        .iter()
        .rev()
        .map(|e| (e.kind.as_str(), e.outcome.as_str()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("other", "ok"),
            ("edit", "ok"),
            ("verify", "fail"),
            ("verify", "ok")
        ]
    );
    assert_eq!(eps[0].verify_class.as_deref(), Some("cargo test"));
    assert_eq!(stop(&c, false), None);

    // Every decision was recorded and survives the restart.
    let r = report(&c);
    assert_eq!((r.turns, r.blocked, r.after_block_verified), (1, 1, 1));
    assert_eq!(r.blocked_while_declared, 0, "\"Done.\" declares nothing");
    assert_eq!(
        (r.verifications, r.turns_with_failure, r.recovered),
        (2, 1, 1)
    );
    assert_eq!(r.median_loop_length, Some(2.0));
}

fn report(c: &DaemonClient) -> GateReport {
    c.call(rpc::GATE_REPORT, &GateReportRequest { since: 0 })
        .unwrap()
}

#[test]
fn disabled_gate_never_blocks() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    let home = tmp.path().join("h");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        format!(
            "repo = {:?}\n[prediction]\nevidence_gate = false\n",
            repo.display().to_string()
        ),
    )
    .unwrap();
    let (_d, c) = start(&home);
    end(
        &c,
        ended("t1", "Write", json!({"file_path": "src/b.rs"}), "ok", ""),
    );
    assert_eq!(stop(&c, false), None);
    let r = report(&c);
    assert_eq!(
        (r.blocked, r.shadow_blocked),
        (0, 1),
        "the ablation arm records what the gate would have done"
    );
}
