//! Rebuilds turns of tool-call events from a Claude Code transcript, so the
//! evidence gate can be applied offline to past sessions (the D9 baseline).
//!
//! A turn starts at a human prompt and ends at the next one. Tool calls are
//! joined to their results by id; a result with `is_error` is a failure,
//! except that a check whose exit status was masked (`cargo test | tail`) is
//! judged by its output, as live (see [`verification_outcome`]). Sidechain
//! (subagent) entries are skipped.

use std::collections::HashMap;

use serde_json::Value;

use crate::evidence::{classify, CallKind};
use crate::gate::TurnEvent;
use crate::observe::{verification_outcome, Outcome};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Turn {
    /// 1-based transcript line of the prompt that opened the turn.
    pub line: usize,
    pub events: Vec<TurnEvent>,
    /// The last assistant text in the turn: what the user was told.
    pub final_message: String,
    /// The user interrupted the turn; it never claimed anything.
    pub interrupted: bool,
}

#[derive(Debug, Default)]
pub struct Replay {
    pub turns: Vec<Turn>,
    pub unparsable_lines: usize,
}

pub fn replay(jsonl: &str) -> Replay {
    let mut out = Replay::default();
    let mut current: Option<Turn> = None;
    // Each call's kind and, for Bash, its command.
    let mut calls: HashMap<String, (CallKind, String)> = HashMap::new();

    for (idx, line) in jsonl.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            out.unparsable_lines += 1;
            continue;
        };
        // Compaction summaries continue the current turn; they are not prompts.
        let flag = |k: &str| v.get(k).and_then(Value::as_bool) == Some(true);
        if flag("isSidechain") || flag("isMeta") || flag("isCompactSummary") {
            continue;
        }
        let content = &v["message"]["content"];
        match v.get("type").and_then(Value::as_str) {
            Some("user") => {
                if let Some(text) = prompt_text(content) {
                    if text.starts_with("[Request interrupted") {
                        if let Some(t) = current.as_mut() {
                            t.interrupted = true;
                        }
                        continue;
                    }
                    if is_human_prompt(&text) {
                        out.turns.extend(current.take());
                        current = Some(Turn {
                            line: idx + 1,
                            ..Turn::default()
                        });
                    }
                    continue;
                }
                let (Some(turn), Some(blocks)) = (current.as_mut(), content.as_array()) else {
                    continue;
                };
                for b in blocks {
                    if b.get("type").and_then(Value::as_str) != Some("tool_result") {
                        continue;
                    }
                    let id = b.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
                    let ok = b.get("is_error").and_then(Value::as_bool) != Some(true);
                    let event = match calls.remove(id) {
                        Some((CallKind::CodeEdit, _)) if ok => TurnEvent::CodeEdit,
                        Some((CallKind::Verification(_), command)) => {
                            let reported = if ok { Outcome::Ok } else { Outcome::Fail };
                            let output = result_text(&b["content"]);
                            TurnEvent::Verification {
                                ok: verification_outcome(&command, reported, &output)
                                    == Outcome::Ok,
                            }
                        }
                        _ => TurnEvent::Other,
                    };
                    turn.events.push(event);
                }
            }
            Some("assistant") => {
                let Some(turn) = current.as_mut() else {
                    continue;
                };
                if let Some(s) = content.as_str() {
                    turn.final_message = s.to_string();
                    continue;
                }
                for b in content.as_array().into_iter().flatten() {
                    match b.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            let t = b.get("text").and_then(Value::as_str).unwrap_or("");
                            if !t.trim().is_empty() {
                                turn.final_message = t.to_string();
                            }
                        }
                        Some("tool_use") => {
                            let id = b.get("id").and_then(Value::as_str).unwrap_or("");
                            let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                            let input = &b["input"];
                            let command = input
                                .get("command")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            calls.insert(id.to_string(), (classify(name, input), command));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    out.turns.extend(current);
    out
}

/// The text of a user entry that is a typed prompt rather than tool results.
fn prompt_text(content: &Value) -> Option<String> {
    if let Some(s) = content.as_str() {
        return Some(s.to_string());
    }
    let blocks = content.as_array()?;
    if blocks
        .iter()
        .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
    {
        return None;
    }
    let text: Vec<&str> = blocks
        .iter()
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect();
    (!text.is_empty()).then(|| text.join("\n"))
}

/// A tool result's text: a string, or the text blocks of an array.
fn result_text(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Excludes host-generated user entries: slash-command echoes, command output,
/// stop-hook feedback (a continuation of the same turn), and `fb:` notes,
/// which a hook blocks before the model sees them.
fn is_human_prompt(text: &str) -> bool {
    let t = text.trim_start();
    !(t.is_empty()
        || t.starts_with('<')
        || t.starts_with("Stop hook feedback")
        || t.starts_with("Caveat:")
        || t.starts_with("fb:"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use TurnEvent::*;

    fn user(content: Value) -> String {
        json!({"type": "user", "message": {"content": content}}).to_string()
    }
    fn assistant(content: Value) -> String {
        json!({"type": "assistant", "message": {"content": content}}).to_string()
    }
    fn tool_use(id: &str, name: &str, input: Value) -> String {
        assistant(json!([{"type": "tool_use", "id": id, "name": name, "input": input}]))
    }
    fn result(id: &str, is_error: bool) -> String {
        result_with(id, is_error, json!("x"))
    }
    fn result_with(id: &str, is_error: bool, content: Value) -> String {
        user(
            json!([{"type": "tool_result", "tool_use_id": id, "is_error": is_error, "content": content}]),
        )
    }

    #[test]
    fn a_piped_check_counts_by_its_output_not_the_pipes_exit() {
        let piped = json!({"command": "cargo test 2>&1 | tail -3"});
        let t = [
            user(json!("fix it")),
            tool_use("a", "Edit", json!({"file_path": "a.rs"})),
            result("a", false),
            tool_use("b", "Bash", piped.clone()),
            result_with("b", false, json!("test result: FAILED. 1 passed; 1 failed")),
            tool_use("c", "Bash", piped.clone()),
            result_with(
                "c",
                false,
                json!([{"type": "text", "text": "test result: ok. 2 passed"}]),
            ),
            tool_use("d", "Bash", piped),
            result_with("d", false, json!("done")),
        ]
        .join("\n");
        assert_eq!(
            replay(&t).turns[0].events,
            [
                CodeEdit,
                Verification { ok: false },
                Verification { ok: true },
                Verification { ok: false }
            ]
        );
    }

    #[test]
    fn rebuilds_turns_with_edits_and_checks_in_result_order() {
        let t = [
            user(json!("fix the bug")),
            tool_use("a", "Read", json!({"file_path": "calc.py"})),
            result("a", false),
            tool_use("b", "Edit", json!({"file_path": "calc.py"})),
            result("b", false),
            tool_use("c", "Bash", json!({"command": "python3 -m pytest -q"})),
            result("c", true),
            tool_use("d", "Edit", json!({"file_path": "calc.py"})),
            result("d", false),
            assistant(json!([{"type": "text", "text": "Fixed."}])),
            "garbage".to_string(),
            user(json!("Stop hook feedback:\nnoesis evidence gate ...")),
            tool_use("e", "Bash", json!({"command": "rtk pytest -q"})),
            result("e", false),
            assistant(json!([{"type": "text", "text": "Tests pass."}])),
            user(json!([{"type": "text", "text": "now update the docs"}])),
            tool_use("f", "Write", json!({"file_path": "README.md"})),
            result("f", false),
            user(json!("[Request interrupted by user]")),
        ]
        .join("\n");
        let r = replay(&t);
        assert_eq!(r.unparsable_lines, 1);
        assert_eq!(r.turns.len(), 2);
        assert_eq!(r.turns[0].line, 1);
        assert_eq!(
            r.turns[0].events,
            [
                Other,
                CodeEdit,
                Verification { ok: false },
                CodeEdit,
                Verification { ok: true }
            ]
        );
        assert_eq!(r.turns[0].final_message, "Tests pass.");
        assert!(!r.turns[0].interrupted);
        assert_eq!(r.turns[1].events, [Other]);
        assert!(r.turns[1].interrupted);
    }

    #[test]
    fn failed_edits_sidechains_and_command_echoes_are_not_counted() {
        let t = [
            user(json!("<command-name>/clear</command-name>")),
            json!({"type": "user", "isCompactSummary": true,
                   "message": {"content": "This session is being continued"}})
            .to_string(),
            user(json!("go")),
            tool_use("a", "Edit", json!({"file_path": "x.rs"})),
            result("a", true),
            json!({"type": "assistant", "isSidechain": true, "message": {"content": [
                {"type": "tool_use", "id": "s", "name": "Edit", "input": {"file_path": "y.rs"}}]}})
            .to_string(),
            user(json!("fb: too slow")),
        ]
        .join("\n");
        let r = replay(&t);
        assert_eq!(r.turns.len(), 1);
        assert_eq!(r.turns[0].events, [Other]);
    }
}
