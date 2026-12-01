//! Codex host shapes (verified against codex-cli 0.162.1, 2026-11-18).
//!
//! Codex fires the same hook events as Claude Code, but:
//! - edits arrive as `apply_patch` with the patch text in `tool_input.command`;
//! - a failing command still fires `PostToolUse` (never `PostToolUseFailure`)
//!   and the payload has no exit code. The rollout file (`transcript_path`)
//!   has it: an `item_completed` event whose `item.id` is the hook's
//!   `tool_use_id`, with `status` and `exit_code`;
//! - assistant text is a `response_item` message with `output_text` blocks.

use serde_json::Value;

use crate::observe::Outcome;
use crate::predict::{predict_line, Lookup};

/// File paths an `apply_patch` patch touches (added, updated, deleted or
/// moved to).
pub fn patch_paths(patch: &str) -> Vec<String> {
    const HEADERS: [&str; 4] = [
        "*** Add File: ",
        "*** Update File: ",
        "*** Delete File: ",
        "*** Move to: ",
    ];
    patch
        .lines()
        .filter_map(|l| HEADERS.iter().find_map(|h| l.strip_prefix(h)))
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

fn completed_items(rollout: &str) -> impl Iterator<Item = (usize, Value)> + '_ {
    rollout.lines().enumerate().filter_map(|(i, line)| {
        let v: Value = serde_json::from_str(line).ok()?;
        (v["payload"]["type"].as_str() == Some("item_completed"))
            .then(|| (i, v["payload"]["item"].clone()))
    })
}

/// How the tool call `item_id` ended, from the rollout, or `None` if it is
/// not there (yet).
pub fn tool_result(rollout: &str, item_id: &str) -> Option<(Outcome, Option<i32>)> {
    let (_, item) = completed_items(rollout).find(|(_, it)| it["id"].as_str() == Some(item_id))?;
    let exit_code = item["exit_code"].as_i64().map(|c| c as i32);
    let outcome = match item["status"].as_str() {
        Some("completed") if exit_code.unwrap_or(0) == 0 => Outcome::Ok,
        Some("completed") | Some("failed") => Outcome::Fail,
        Some(_) => Outcome::Interrupted,
        None => Outcome::Unknown,
    };
    Some((outcome, exit_code))
}

/// Tool items end a stretch of assistant text; messages do not.
fn is_tool_item(item: &Value) -> bool {
    !matches!(
        item["type"].as_str(),
        Some("AgentMessage" | "UserMessage" | "Reasoning") | None
    )
}

/// The `predict:` line written before tool call `item_id`: assistant text
/// since the previous tool item completed.
pub fn find_prediction(rollout: &str, item_id: &str) -> Lookup {
    let mut pending: Vec<String> = Vec::new();
    for line in rollout.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let p = &v["payload"];
        match p["type"].as_str() {
            Some("message") if p["role"].as_str() == Some("assistant") => {
                for b in p["content"].as_array().into_iter().flatten() {
                    if let Some(t) = b["text"].as_str() {
                        pending.push(t.to_string());
                    }
                }
            }
            Some("item_completed") => {
                let item = &p["item"];
                if item["id"].as_str() == Some(item_id) {
                    return pending
                        .iter()
                        .rev()
                        .find_map(|t| predict_line(t))
                        .map_or(Lookup::NoPrediction, Lookup::Found);
                }
                if is_tool_item(item) {
                    pending.clear();
                }
            }
            _ => {}
        }
    }
    Lookup::NotYetWritten
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn said(text: &str) -> String {
        json!({"type": "response_item", "payload": {"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": text}]}})
        .to_string()
    }

    fn done(id: &str, kind: &str, status: Option<&str>, exit: Option<i32>) -> String {
        json!({"type": "event_msg", "payload": {"type": "item_completed",
            "item": {"type": kind, "id": id, "status": status, "exit_code": exit}}})
        .to_string()
    }

    /// Ordering as captured from a real `codex exec` rollout.
    fn rollout() -> String {
        [
            done("u1", "UserMessage", None, None),
            done("m1", "AgentMessage", None, None),
            said("Reproducing first.\npredict: AssertionError"),
            done("exec-1", "CommandExecution", Some("failed"), Some(1)),
            done("exec-2", "FileChange", Some("completed"), None),
            done("m2", "AgentMessage", None, None),
            said("predict: 1 passed"),
            done("exec-3", "CommandExecution", Some("completed"), Some(0)),
            done("exec-4", "CommandExecution", Some("completed"), Some(2)),
            done("exec-5", "CommandExecution", Some("declined"), None),
        ]
        .join("\n")
    }

    #[test]
    fn patch_paths_cover_every_header() {
        let p = "*** Begin Patch\n*** Update File: src/a.rs\n@@\n-x\n+y\n*** Add File: README.md\n\
                 +hi\n*** Delete File: old.py\n*** Update File: b.rs\n*** Move to: c.rs\n*** End Patch";
        assert_eq!(
            patch_paths(p),
            ["src/a.rs", "README.md", "old.py", "b.rs", "c.rs"]
        );
        assert!(patch_paths("echo hi").is_empty());
    }

    #[test]
    fn tool_results_come_from_the_rollout() {
        let r = rollout();
        assert_eq!(tool_result(&r, "exec-1"), Some((Outcome::Fail, Some(1))));
        assert_eq!(tool_result(&r, "exec-2"), Some((Outcome::Ok, None)));
        assert_eq!(tool_result(&r, "exec-3"), Some((Outcome::Ok, Some(0))));
        assert_eq!(tool_result(&r, "exec-4"), Some((Outcome::Fail, Some(2))));
        assert_eq!(
            tool_result(&r, "exec-5"),
            Some((Outcome::Interrupted, None))
        );
        assert_eq!(tool_result(&r, "exec-9"), None);
    }

    #[test]
    fn predictions_join_to_their_tool_item() {
        let r = rollout();
        assert_eq!(
            find_prediction(&r, "exec-1"),
            Lookup::Found("AssertionError".into())
        );
        assert_eq!(find_prediction(&r, "exec-2"), Lookup::NoPrediction);
        assert_eq!(
            find_prediction(&r, "exec-3"),
            Lookup::Found("1 passed".into())
        );
        assert_eq!(find_prediction(&r, "exec-4"), Lookup::NoPrediction);
        assert_eq!(find_prediction(&r, "exec-9"), Lookup::NotYetWritten);
    }
}
