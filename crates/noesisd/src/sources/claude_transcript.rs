//! Reads Claude Code session transcripts (JSONL) as the event source until
//! Noesis episodes exist. Only `user` / `assistant` entries are used; meta and
//! sidechain (subagent) entries are skipped.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::Value;

use crate::util::truncate;

const TOOL_INPUT_MAX: usize = 1500;
const TOOL_RESULT_MAX: usize = 2000;
const TEXT_MAX: usize = 4000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    HumanPrompt,
    AssistantText,
    ToolUse,
    ToolResult,
}

impl EntryKind {
    fn label(self) -> &'static str {
        match self {
            EntryKind::HumanPrompt => "user",
            EntryKind::AssistantText => "assistant",
            EntryKind::ToolUse => "tool call",
            EntryKind::ToolResult => "tool result",
        }
    }
}

#[derive(Debug, Clone)]
pub struct TranscriptEntry {
    pub uuid: String,
    pub kind: EntryKind,
    pub text: String,
}

#[derive(Debug, Default)]
pub struct TranscriptSlice {
    pub entries: Vec<TranscriptEntry>,
    /// Lines that were not valid JSON (reported, not hidden).
    pub unparsable_lines: usize,
}

/// Entries from the start of the `turns_back`-th last human prompt to the end.
pub fn read_last_turns(path: &Path, turns_back: u32) -> Result<TranscriptSlice> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    Ok(last_turns(&text, turns_back))
}

pub fn last_turns(jsonl: &str, turns_back: u32) -> TranscriptSlice {
    let mut all = Vec::new();
    let mut unparsable = 0;
    for line in jsonl.lines().filter(|l| !l.trim().is_empty()) {
        match serde_json::from_str::<Value>(line) {
            Ok(v) => all.extend(entries_of(&v)),
            Err(_) => unparsable += 1,
        }
    }
    let prompts: Vec<usize> = all
        .iter()
        .enumerate()
        .filter(|(_, e)| e.kind == EntryKind::HumanPrompt)
        .map(|(i, _)| i)
        .collect();
    let start = if prompts.is_empty() || turns_back == 0 {
        0
    } else {
        let k = (turns_back as usize).min(prompts.len());
        prompts[prompts.len() - k]
    };
    TranscriptSlice {
        entries: all.split_off(start),
        unparsable_lines: unparsable,
    }
}

fn entries_of(v: &Value) -> Vec<TranscriptEntry> {
    let ty = v.get("type").and_then(Value::as_str).unwrap_or("");
    if ty != "user" && ty != "assistant" {
        return vec![];
    }
    if v.get("isMeta").and_then(Value::as_bool) == Some(true)
        || v.get("isSidechain").and_then(Value::as_bool) == Some(true)
    {
        return vec![];
    }
    let uuid = v
        .get("uuid")
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_string();
    let content = &v["message"]["content"];
    let mk = |kind, text: String| TranscriptEntry {
        uuid: uuid.clone(),
        kind,
        text,
    };

    if let Some(s) = content.as_str() {
        let kind = if ty == "user" {
            EntryKind::HumanPrompt
        } else {
            EntryKind::AssistantText
        };
        return vec![mk(kind, truncate(s, TEXT_MAX))];
    }
    let Some(blocks) = content.as_array() else {
        return vec![];
    };
    let has_tool_result = blocks
        .iter()
        .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"));
    let mut out = Vec::new();
    for b in blocks {
        match b.get("type").and_then(Value::as_str) {
            Some("text") => {
                let t = b.get("text").and_then(Value::as_str).unwrap_or("");
                let kind = match (ty, has_tool_result) {
                    ("user", false) => EntryKind::HumanPrompt,
                    ("user", true) => EntryKind::ToolResult,
                    _ => EntryKind::AssistantText,
                };
                out.push(mk(kind, truncate(t, TEXT_MAX)));
            }
            Some("tool_use") => {
                let name = b.get("name").and_then(Value::as_str).unwrap_or("?");
                let input = b.get("input").map(Value::to_string).unwrap_or_default();
                out.push(mk(
                    EntryKind::ToolUse,
                    format!("{name} {}", truncate(&input, TOOL_INPUT_MAX)),
                ));
            }
            Some("tool_result") => {
                let text = tool_result_text(b.get("content"));
                let err = b.get("is_error").and_then(Value::as_bool) == Some(true);
                let prefix = if err { "[error] " } else { "" };
                out.push(mk(
                    EntryKind::ToolResult,
                    format!("{prefix}{}", truncate(&text, TOOL_RESULT_MAX)),
                ));
            }
            _ => {} // thinking, images: not part of the brief
        }
    }
    out
}

fn tool_result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Markdown rendering used for the snapshot and the fixer brief.
pub fn render(entries: &[TranscriptEntry]) -> String {
    let mut out = String::new();
    for e in entries {
        let short: String = e.uuid.chars().take(8).collect();
        out.push_str(&format!(
            "#### {} ({short})\n{}\n\n",
            e.kind.label(),
            e.text
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn line(v: Value) -> String {
        format!("{v}\n")
    }

    fn sample() -> String {
        [
            line(json!({"type":"user","uuid":"u1","message":{"content":"first prompt"}})),
            line(json!({"type":"assistant","uuid":"a1","message":{"content":[
                {"type":"thinking","thinking":"hmm"},
                {"type":"text","text":"ok"},
                {"type":"tool_use","name":"Bash","input":{"command":"ls"}}]}})),
            line(json!({"type":"user","uuid":"r1","message":{"content":[
                {"type":"tool_result","content":"a.txt","is_error":false}]}})),
            line(json!({"type":"user","uuid":"m1","isMeta":true,"message":{"content":"meta"}})),
            line(json!({"type":"system","uuid":"s1"})),
            "not json\n".to_string(),
            line(json!({"type":"user","uuid":"u2","message":{"content":"second prompt"}})),
            line(json!({"type":"assistant","uuid":"a2","isSidechain":true,"message":{"content":"sub"}})),
            line(json!({"type":"assistant","uuid":"a3","message":{"content":[{"type":"text","text":"done"}]}})),
        ]
        .concat()
    }

    #[test]
    fn last_turn_starts_at_last_human_prompt() {
        let s = last_turns(&sample(), 1);
        let ids: Vec<_> = s.entries.iter().map(|e| e.uuid.as_str()).collect();
        assert_eq!(ids, ["u2", "a3"]);
        assert_eq!(s.unparsable_lines, 1);
    }

    #[test]
    fn two_turns_include_tools_and_skip_meta_thinking_sidechain() {
        let s = last_turns(&sample(), 2);
        let kinds: Vec<_> = s
            .entries
            .iter()
            .map(|e| (e.uuid.as_str(), e.kind))
            .collect();
        assert_eq!(
            kinds,
            [
                ("u1", EntryKind::HumanPrompt),
                ("a1", EntryKind::AssistantText),
                ("a1", EntryKind::ToolUse),
                ("r1", EntryKind::ToolResult),
                ("u2", EntryKind::HumanPrompt),
                ("a3", EntryKind::AssistantText),
            ]
        );
        assert!(s.entries[2].text.starts_with("Bash {\"command\":\"ls\"}"));
    }

    #[test]
    fn more_turns_than_exist_returns_everything() {
        assert_eq!(last_turns(&sample(), 99).entries.len(), 6);
        assert!(last_turns("", 1).entries.is_empty());
    }
}
