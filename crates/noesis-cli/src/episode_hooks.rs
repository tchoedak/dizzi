//! HookEntry for build item 1: Claude Code `SessionStart`, `PostToolUse`,
//! `PostToolUseFailure` and `Stop`. Each maps the host payload to one RPC
//! and maps the answer back to the host's output format (spike O5).
//!
//! Not a safety path (D2): when noesisd is unreachable the hook lets the
//! session continue and says so once per session, never silently.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use noesis_client::{ClientError, DaemonClient};
use noesis_contracts::{rpc, HookContext, SessionStarted, StopDecision, StopRequested, ToolEnded};
use noesis_episodes::observe::exit_code_from_error;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::util::write_private_new;

/// Output sent to noesisd is bounded; test summaries are at the end.
const OUTPUT_TAIL_CHARS: usize = 4000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookKind {
    SessionStart,
    PostTool,
    Stop,
}

impl HookKind {
    fn name(self) -> &'static str {
        match self {
            HookKind::SessionStart => "session-start",
            HookKind::PostTool => "post-tool",
            HookKind::Stop => "stop",
        }
    }
}

#[derive(Debug, Deserialize)]
struct HookInput {
    session_id: String,
    hook_event_name: Option<String>,
    prompt_id: Option<String>,
    cwd: Option<String>,
    transcript_path: Option<String>,
    tool_name: Option<String>,
    tool_use_id: Option<String>,
    #[serde(default)]
    tool_input: Value,
    #[serde(default)]
    tool_response: Value,
    error: Option<String>,
    #[serde(default)]
    is_interrupt: bool,
    duration_ms: Option<u64>,
    #[serde(default)]
    stop_hook_active: bool,
}

/// Returns the hook's stdout, or `None` for no output.
pub fn handle(kind: HookKind, input: &str, home: &Path, client: &DaemonClient) -> Option<String> {
    let parsed: HookInput = match serde_json::from_str(input).context("parse hook input") {
        Ok(p) => p,
        Err(e) => return Some(system_message(&format!("noesis {}: {e:#}", kind.name()))),
    };
    match call(kind, &parsed, client) {
        Ok(out) => out,
        Err(ClientError::Unreachable { .. }) => warn_once(home, &parsed.session_id),
        Err(e) => Some(system_message(&format!(
            "noesis {}: {e} (session continues without it)",
            kind.name()
        ))),
    }
}

fn call(
    kind: HookKind,
    h: &HookInput,
    client: &DaemonClient,
) -> Result<Option<String>, ClientError> {
    match kind {
        HookKind::SessionStart => {
            let r: HookContext = client.call(
                rpc::SESSION_START,
                &SessionStarted {
                    session_id: h.session_id.clone(),
                    cwd: h.cwd.clone(),
                },
            )?;
            Ok(r.context.map(|c| add_context("SessionStart", &c)))
        }
        HookKind::PostTool => {
            let event = h.hook_event_name.as_deref().unwrap_or("PostToolUse");
            let r: HookContext = client.call(rpc::EPISODE_END, &tool_ended(h, event))?;
            Ok(r.context.map(|c| add_context(event, &c)))
        }
        HookKind::Stop => {
            let r: StopDecision = client.call(
                rpc::SESSION_STOP,
                &StopRequested {
                    session_id: h.session_id.clone(),
                    prompt_id: h.prompt_id.clone(),
                    stop_hook_active: h.stop_hook_active,
                },
            )?;
            Ok(r.block_reason
                .map(|reason| json!({"decision": "block", "reason": reason}).to_string()))
        }
    }
}

/// Success fires `PostToolUse`; a non-zero exit fires `PostToolUseFailure`
/// with `Exit code N` in `error` (spike O5).
fn tool_ended(h: &HookInput, event: &str) -> ToolEnded {
    let (outcome, exit_code, output) = if event == "PostToolUseFailure" {
        let err = h.error.clone().unwrap_or_default();
        let outcome = if h.is_interrupt {
            "interrupted"
        } else {
            "fail"
        };
        (outcome, exit_code_from_error(&err), err)
    } else {
        let r = &h.tool_response;
        let interrupted = r.get("interrupted").and_then(Value::as_bool) == Some(true);
        let text = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let output = if h.tool_name.as_deref() == Some("Bash") {
            format!("{}\n{}", text("stdout"), text("stderr"))
        } else {
            String::new()
        };
        (if interrupted { "interrupted" } else { "ok" }, None, output)
    };
    ToolEnded {
        session_id: h.session_id.clone(),
        prompt_id: h.prompt_id.clone(),
        tool_use_id: h.tool_use_id.clone().unwrap_or_default(),
        tool_name: h.tool_name.clone().unwrap_or_default(),
        tool_input: h.tool_input.clone(),
        outcome: outcome.to_string(),
        exit_code,
        output_tail: tail_chars(output.trim(), OUTPUT_TAIL_CHARS),
        duration_ms: h.duration_ms,
        cwd: h.cwd.clone(),
        transcript_path: h.transcript_path.clone(),
    }
}

fn add_context(event: &str, context: &str) -> String {
    json!({"hookSpecificOutput": {"hookEventName": event, "additionalContext": context}})
        .to_string()
}

fn system_message(msg: &str) -> String {
    json!({ "systemMessage": msg }).to_string()
}

/// Tells the user once per session that episodes are off, then stays quiet.
fn warn_once(home: &Path, session_id: &str) -> Option<String> {
    let safe: String = session_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    let marker = home
        .join("warned")
        .join(if safe.is_empty() { "unknown" } else { &safe });
    // If the marker cannot be written, warn every time rather than never.
    let first = fs::create_dir_all(home.join("warned"))
        .map_err(anyhow::Error::from)
        .and_then(|_| write_private_new(&marker, ""))
        .unwrap_or(true);
    first.then(|| {
        system_message(
            "noesis: noesisd is not running, so episodes, predictions and the evidence gate are \
             off for this session. Start it with `noesisd &` (or its launch agent).",
        )
    })
}

fn tail_chars(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        s.to_string()
    } else {
        s.chars().skip(n - max).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(v: Value) -> HookInput {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn failure_payload_maps_to_fail_with_exit_code() {
        let h = input(json!({
            "session_id": "s", "hook_event_name": "PostToolUseFailure", "tool_name": "Bash",
            "tool_use_id": "t", "tool_input": {"command": "ls /x"},
            "error": "Exit code 2\nls: /x: No such file", "is_interrupt": false
        }));
        let t = tool_ended(&h, "PostToolUseFailure");
        assert_eq!((t.outcome.as_str(), t.exit_code), ("fail", Some(2)));
        assert!(t.output_tail.contains("No such file"));
    }

    #[test]
    fn success_payload_uses_bash_stdout_and_ignores_other_tool_output() {
        let h = input(json!({
            "session_id": "s", "tool_name": "Bash", "tool_use_id": "t",
            "tool_response": {"stdout": "Pytest: 1 passed", "stderr": "", "interrupted": false}
        }));
        let t = tool_ended(&h, "PostToolUse");
        assert_eq!(
            (t.outcome.as_str(), t.output_tail.as_str()),
            ("ok", "Pytest: 1 passed")
        );
        let h = input(json!({
            "session_id": "s", "tool_name": "Read", "tool_use_id": "t",
            "tool_response": {"file": {"content": "big file"}}
        }));
        assert_eq!(tool_ended(&h, "PostToolUse").output_tail, "");
    }

    #[test]
    fn unreachable_daemon_warns_once_per_session() {
        let home = tempfile::tempdir().unwrap();
        assert!(warn_once(home.path(), "abc-1").is_some());
        assert!(warn_once(home.path(), "abc-1").is_none());
        assert!(warn_once(home.path(), "abc-2").is_some());
        assert!(warn_once(home.path(), "../../etc").is_some());
        assert!(home.path().join("warned/etc").exists());
    }
}
