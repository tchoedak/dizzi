//! HookEntry for the review (build item 5): a Claude Code `Stop` hook run
//! with `asyncRewake`. It waits for noesisd's review and, when the review
//! should wake the session, exits 2 with the findings on stderr (spike
//! review-async-rewake).

use std::time::Duration;

use anyhow::{Context, Result};
use noesis_client::{ClientError, DaemonClient};
use noesis_contracts::{rpc, ReviewOutcome, ReviewRequested};
use serde::Deserialize;

/// Less than the hook's 600s timeout: a review past this is lost anyway.
pub const WAIT: Duration = Duration::from_secs(590);

/// Exit code that makes Claude Code wake the session.
pub const WAKE: u8 = 2;

#[derive(Debug, Deserialize)]
struct Input {
    session_id: String,
    prompt_id: Option<String>,
    #[serde(default)]
    stop_hook_active: bool,
    last_assistant_message: Option<String>,
    cwd: Option<String>,
    transcript_path: Option<String>,
}

/// `None` when there is nothing to review: Codex sends no `prompt_id`, and
/// cannot be woken from a background hook.
pub fn request(input: &str) -> Result<Option<ReviewRequested>> {
    let i: Input = serde_json::from_str(input).context("parse Stop hook input")?;
    Ok(i.prompt_id.map(|prompt_id| ReviewRequested {
        session_id: i.session_id,
        prompt_id: Some(prompt_id),
        stop_hook_active: i.stop_hook_active,
        last_message: i.last_assistant_message,
        cwd: i.cwd,
        transcript_path: i.transcript_path,
    }))
}

/// The exit code and stderr for an outcome.
pub fn exit_for(o: &ReviewOutcome) -> (u8, Option<&str>) {
    match &o.wake {
        Some(msg) => (WAKE, Some(msg)),
        None => (0, None),
    }
}

/// Runs the hook: the exit code, and what to print on stderr. A noesisd
/// that is down was already reported by the other hooks, so it is quiet
/// here; any other failure is printed and exits 1.
pub fn run(input: &str, client: &DaemonClient) -> (u8, Option<String>) {
    let req = match request(input) {
        Ok(Some(r)) => r,
        Ok(None) => return (0, None),
        Err(e) => return (1, Some(format!("noesis review: {e:#}"))),
    };
    match client.call::<_, ReviewOutcome>(rpc::REVIEW_TURN, &req) {
        Ok(o) => {
            let (code, msg) = exit_for(&o);
            (code, msg.map(str::to_string))
        }
        Err(ClientError::Unreachable { .. }) => (0, None),
        Err(e) => (1, Some(format!("noesis review: {e}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_stops_become_requests_and_codex_stops_do_not() {
        let r = request(
            r#"{"session_id": "s", "prompt_id": "p", "hook_event_name": "Stop",
                "stop_hook_active": true, "last_assistant_message": "done", "cwd": "/r"}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(r.prompt_id.as_deref(), Some("p"));
        assert!(r.stop_hook_active);
        assert_eq!(r.last_message.as_deref(), Some("done"));
        assert!(request(r#"{"session_id": "s", "turn_id": "t"}"#)
            .unwrap()
            .is_none());
        assert!(request("not json").is_err());
    }

    #[test]
    fn a_wake_exits_2_with_the_message() {
        let wake = ReviewOutcome {
            wake: Some("fix it".into()),
        };
        assert_eq!(exit_for(&wake), (2, Some("fix it")));
        assert_eq!(exit_for(&ReviewOutcome::default()), (0, None));
    }
}
