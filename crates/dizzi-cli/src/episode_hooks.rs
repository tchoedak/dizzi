//! HookEntry for build item 1: Claude Code `SessionStart`, `PostToolUse`,
//! `PostToolUseFailure` and `Stop`. Each maps the host payload to one RPC
//! and maps the answer back to the host's output format (spike O5).
//!
//! Codex fires the same events (verified 2026-11-18, codex-cli 0.162.1) with
//! three differences handled here: the turn key is `turn_id`, `tool_response`
//! is a plain string, and a failing command still fires `PostToolUse` with no
//! exit code, so the result is read from the rollout file instead.
//!
//! Not a safety path (D2): when dizzid is unreachable the hook lets the
//! session continue and says so once per session, never silently.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use dizzi_client::{ClientError, DaemonClient};
use dizzi_contracts::{rpc, HookContext, SessionStarted, StopDecision, StopRequested, ToolEnded};
use dizzi_episodes::codex;
use dizzi_episodes::observe::{exit_code_from_error, Outcome};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::util::write_private_new;

/// Output sent to dizzid is bounded; test summaries are at the end.
const OUTPUT_TAIL_CHARS: usize = 4000;
/// How much of a Codex rollout to scan for a tool result.
const ROLLOUT_TAIL_BYTES: u64 = 512 * 1024;
/// The rollout may lag the hook: retry briefly, then record `unknown`.
const ROLLOUT_RETRIES: u32 = 8;
const ROLLOUT_RETRY_DELAY: Duration = Duration::from_millis(25);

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
    /// Codex's turn key; Claude Code sends `prompt_id` instead.
    turn_id: Option<String>,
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
    /// `Stop` only: the message the turn ends on (spike O5).
    last_assistant_message: Option<String>,
}

/// Returns the hook's stdout, or `None` for no output.
pub fn handle(kind: HookKind, input: &str, home: &Path, client: &DaemonClient) -> Option<String> {
    let parsed: HookInput = match serde_json::from_str(input).context("parse hook input") {
        Ok(p) => p,
        Err(e) => return Some(system_message(&format!("dizzi {}: {e:#}", kind.name()))),
    };
    match call(kind, &parsed, client) {
        Ok(out) => out,
        Err(ClientError::Unreachable { .. }) => warn_once(home, &parsed.session_id),
        Err(e) => Some(system_message(&format!(
            "dizzi {}: {e} (session continues without it)",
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
            let codex_result = h.is_codex().then(|| codex_tool_result(h));
            let r: HookContext =
                client.call(rpc::EPISODE_END, &tool_ended(h, event, codex_result))?;
            Ok(r.context.map(|c| add_context(event, &c)))
        }
        HookKind::Stop => {
            let r: StopDecision = client.call(rpc::SESSION_STOP, &stop_requested(h))?;
            Ok(r.block_reason
                .map(|reason| json!({"decision": "block", "reason": reason}).to_string()))
        }
    }
}

impl HookInput {
    /// Codex sends `turn_id` and no `prompt_id`.
    fn is_codex(&self) -> bool {
        self.prompt_id.is_none() && self.turn_id.is_some()
    }

    fn turn(&self) -> Option<String> {
        self.prompt_id.clone().or_else(|| self.turn_id.clone())
    }
}

/// How a Codex tool call ended, from its rollout. `None` when the rollout
/// cannot be read or has no result for the call after a short wait.
fn codex_tool_result(h: &HookInput) -> Option<(Outcome, Option<i32>)> {
    let (path, id) = (h.transcript_path.as_deref()?, h.tool_use_id.as_deref()?);
    for attempt in 0..=ROLLOUT_RETRIES {
        let tail = read_tail(Path::new(path), ROLLOUT_TAIL_BYTES).ok()?;
        if let Some(r) = codex::tool_result(&tail, id) {
            return Some(r);
        }
        if attempt < ROLLOUT_RETRIES {
            thread::sleep(ROLLOUT_RETRY_DELAY);
        }
    }
    None
}

fn read_tail(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(max_bytes)))?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Claude Code: success fires `PostToolUse`; a non-zero exit fires
/// `PostToolUseFailure` with `Exit code N` in `error` (spike O5).
/// Codex: always `PostToolUse`; `codex_result` is the result from the
/// rollout, `Some(None)` when it could not be found (recorded `unknown`).
fn tool_ended(
    h: &HookInput,
    event: &str,
    codex_result: Option<Option<(Outcome, Option<i32>)>>,
) -> ToolEnded {
    let (outcome, exit_code, output) = if let Some(result) = codex_result {
        let (outcome, exit_code) = result.unwrap_or((Outcome::Unknown, None));
        let output = match (&h.tool_response, h.tool_name.as_deref()) {
            (Value::String(s), Some("Bash")) => s.clone(),
            _ => String::new(),
        };
        (outcome.as_str(), exit_code, output)
    } else if event == "PostToolUseFailure" {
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
        prompt_id: h.turn(),
        tool_use_id: h.tool_use_id.clone().unwrap_or_default(),
        tool_name: h.tool_name.clone().unwrap_or_default(),
        tool_input: h.tool_input.clone(),
        outcome: outcome.to_string(),
        exit_code,
        output_tail: tail_chars(output.trim(), OUTPUT_TAIL_CHARS),
        duration_ms: h.duration_ms,
        cwd: h.cwd.clone(),
        transcript_path: h.transcript_path.clone(),
        host: h.is_codex().then(|| "codex".to_string()),
    }
}

fn stop_requested(h: &HookInput) -> StopRequested {
    StopRequested {
        session_id: h.session_id.clone(),
        prompt_id: h.turn(),
        stop_hook_active: h.stop_hook_active,
        last_message: h.last_assistant_message.clone(),
        cwd: h.cwd.clone(),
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
        let start = if crate::autostart::enabled() {
            format!(
                "dizzi could not start it; why is in {}",
                crate::autostart::log_path(home).display()
            )
        } else {
            "DIZZI_AUTOSTART=off, so start it with `dizzi daemon &`".to_string()
        };
        system_message(&format!(
            "dizzi: dizzid is not running, so episodes, predictions and the evidence gate are \
             off for this session; {start}."
        ))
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
        let t = tool_ended(&h, "PostToolUseFailure", None);
        assert_eq!((t.outcome.as_str(), t.exit_code), ("fail", Some(2)));
        assert!(t.output_tail.contains("No such file"));
    }

    #[test]
    fn success_payload_uses_bash_stdout_and_ignores_other_tool_output() {
        let h = input(json!({
            "session_id": "s", "tool_name": "Bash", "tool_use_id": "t",
            "tool_response": {"stdout": "Pytest: 1 passed", "stderr": "", "interrupted": false}
        }));
        let t = tool_ended(&h, "PostToolUse", None);
        assert_eq!(
            (t.outcome.as_str(), t.output_tail.as_str()),
            ("ok", "Pytest: 1 passed")
        );
        let h = input(json!({
            "session_id": "s", "tool_name": "Read", "tool_use_id": "t",
            "tool_response": {"file": {"content": "big file"}}
        }));
        assert_eq!(tool_ended(&h, "PostToolUse", None).output_tail, "");
    }

    #[test]
    fn codex_payload_uses_turn_id_string_output_and_the_rollout_result() {
        let dir = tempfile::tempdir().unwrap();
        let rollout = dir.path().join("rollout.jsonl");
        let done = json!({"type": "event_msg", "payload": {"type": "item_completed",
            "item": {"type": "CommandExecution", "id": "exec-1", "status": "failed", "exit_code": 1}}});
        fs::write(&rollout, format!("cut line\n{done}\n")).unwrap();
        let payload = |id: &str| {
            input(json!({
                "session_id": "s", "turn_id": "turn-1", "hook_event_name": "PostToolUse",
                "tool_name": "Bash", "tool_use_id": id, "tool_input": {"command": "rtk pytest"},
                "tool_response": "1 failed\n", "transcript_path": rollout.display().to_string()
            }))
        };
        let h = payload("exec-1");
        assert!(h.is_codex());
        let t = tool_ended(&h, "PostToolUse", Some(codex_tool_result(&h)));
        assert_eq!(
            (t.outcome.as_str(), t.exit_code, t.prompt_id.as_deref()),
            ("fail", Some(1), Some("turn-1"))
        );
        assert_eq!(
            (t.output_tail.as_str(), t.host.as_deref()),
            ("1 failed", Some("codex"))
        );
        // Not in the rollout: recorded as unknown rather than guessed.
        let h = payload("exec-2");
        let t = tool_ended(&h, "PostToolUse", Some(codex_tool_result(&h)));
        assert_eq!((t.outcome.as_str(), t.exit_code), ("unknown", None));
    }

    #[test]
    fn stop_carries_the_final_message_when_the_host_sends_one() {
        let r = stop_requested(&input(json!({
            "session_id": "s", "prompt_id": "p", "hook_event_name": "Stop",
            "stop_hook_active": true, "last_assistant_message": "It is unverified."
        })));
        assert_eq!(r.prompt_id.as_deref(), Some("p"));
        assert!(r.stop_hook_active);
        assert_eq!(r.last_message.as_deref(), Some("It is unverified."));
        let r = stop_requested(&input(json!({"session_id": "s", "turn_id": "t"})));
        assert_eq!((r.prompt_id.as_deref(), r.last_message), (Some("t"), None));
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
