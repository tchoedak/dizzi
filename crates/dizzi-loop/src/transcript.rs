//! TranscriptSink: the session written as JSONL in Claude Code's shape, so
//! dizzid's readers (predictions, prompts for sleep and the reports) work
//! on dizzi's own sessions unchanged. Human prompts are `user` entries
//! with string content; everything dizzi injects is marked `isMeta`, so it
//! is never mistaken for a human prompt.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::api::Settings;
use crate::header::Ledger;

pub struct Transcript {
    path: PathBuf,
    file: File,
    session_id: String,
}

impl Transcript {
    pub fn create(dir: &Path, session_id: &str) -> Result<Self> {
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let path = dir.join(format!("{session_id}.jsonl"));
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        Ok(Self {
            path,
            file,
            session_id: session_id.to_string(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn write(&mut self, mut entry: Value) -> Result<()> {
        entry["sessionId"] = json!(self.session_id);
        entry["timestamp"] = json!(rfc3339(SystemTime::now()));
        let mut line = serde_json::to_string(&entry)?;
        line.push('\n');
        self.file
            .write_all(line.as_bytes())
            .and_then(|()| self.file.flush())
            .with_context(|| format!("write {}", self.path.display()))
    }

    pub fn human(&mut self, prompt_id: &str, text: &str) -> Result<()> {
        self.write(json!({"type": "user", "promptId": prompt_id,
            "message": {"role": "user", "content": text}}))
    }

    /// A user-role message dizzi wrote: tool results, gate feedback, a
    /// review's findings.
    pub fn meta(&mut self, prompt_id: &str, content: &Value) -> Result<()> {
        self.write(
            json!({"type": "user", "isMeta": true, "promptId": prompt_id,
            "message": {"role": "user", "content": content}}),
        )
    }

    /// What a resume needs that no message carries: the system prompt as
    /// sent, the settings and the workspace. The first entry of a session.
    /// The initial MCP tools are recorded too.
    pub fn session(
        &mut self,
        system: &str,
        settings: &Settings,
        workspace: &Path,
        mcp: &[crate::mcp::McpTool],
    ) -> Result<()> {
        let mut e = json!({"type": "system", "subtype": "dizzi_session", "isMeta": true,
            "system": system, "provider": settings.provider.name(),
            "model": settings.model, "effort": settings.effort.as_str(),
            "maxTokens": settings.max_tokens, "web": settings.web, "cwd": workspace.display().to_string()});
        if !mcp.is_empty() {
            e["mcp"] = serde_json::to_value(mcp)?;
        }
        self.write(e)
    }

    /// The next request's MCP definitions and corresponding system prompt.
    pub fn mcp(&mut self, system: &str, tools: &[crate::mcp::McpTool]) -> Result<()> {
        self.write(
            json!({"type":"system", "subtype":"dizzi_mcp", "isMeta":true,
            "system":system, "mcp":tools}),
        )
    }

    /// A switch of model or effort (or both), from the next request on.
    /// `reason` says why when dizzi switched, not the human (a failover).
    pub fn settings(&mut self, settings: &Settings, reason: Option<&str>) -> Result<()> {
        let mut e = json!({"type": "system", "subtype": "dizzi_settings", "isMeta": true,
            "provider": settings.provider.name(), "model": settings.model,
            "effort": settings.effort.as_str(), "maxTokens": settings.max_tokens,
            "web": settings.web});
        if let Some(r) = reason {
            e["reason"] = json!(r);
        }
        self.write(e)
    }

    /// The workspace header sent with a request, and the ledger it was
    /// rendered from. A system entry, so no reader takes it for a prompt.
    pub fn header(&mut self, prompt_id: &str, text: &str, ledger: &Ledger) -> Result<()> {
        self.write(
            json!({"type": "system", "subtype": "dizzi_header", "isMeta": true,
            "promptId": prompt_id, "content": text, "ledger": ledger}),
        )
    }

    /// A nap (inspiration 13.3): the conversation before this entry is
    /// cleared, and the next message starts a new one.
    pub fn nap(&mut self, prompt_id: &str, context_tokens: u64) -> Result<()> {
        self.write(
            json!({"type": "system", "subtype": "dizzi_nap", "isMeta": true,
            "promptId": prompt_id, "contextTokens": context_tokens}),
        )
    }

    /// A tool output the gate changed: which rule, and how much it held back.
    pub fn gated(
        &mut self,
        prompt_id: &str,
        tool_use_id: &str,
        rule: &str,
        raw: usize,
        admitted: usize,
    ) -> Result<()> {
        self.write(
            json!({"type": "system", "subtype": "dizzi_gated", "isMeta": true,
            "promptId": prompt_id, "toolUseId": tool_use_id, "rule": rule,
            "rawChars": raw, "admittedChars": admitted}),
        )
    }

    /// A child process still running after its bash call returned.
    pub fn background(
        &mut self,
        prompt_id: &str,
        process: &crate::tools::BackgroundProcess,
    ) -> Result<()> {
        self.write(
            json!({"type": "system", "subtype": "dizzi_background", "isMeta": true,
            "promptId": prompt_id, "pid": process.pid, "command": process.command}),
        )
    }

    /// One Messages API response, with the fields Claude Code records: the
    /// model that actually answered (a refusal fallback may change it), the
    /// stop reason and the usage, so a report can price the session.
    pub fn assistant(&mut self, prompt_id: &str, response: &Value) -> Result<()> {
        self.write(json!({"type": "assistant", "promptId": prompt_id,
            "message": {"id": response["id"], "role": "assistant",
                "model": response["model"], "content": response["content"],
                "stop_reason": response["stop_reason"], "usage": response["usage"]}}))
    }
}

/// `2026-11-24T17:59:31.155Z`.
pub fn rfc3339(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's civil-from-days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        d.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn timestamps_are_rfc3339_utc() {
        let t = UNIX_EPOCH + Duration::from_millis(1_795_382_016_155);
        assert_eq!(rfc3339(t), "2026-11-22T21:13:36.155Z");
        // dizzid's readers parse what this writes.
        assert_eq!(
            dizzi_episodes::prompts::parse_rfc3339(&rfc3339(t)),
            Some(1_795_382_016)
        );
    }

    #[test]
    fn entries_are_claude_shaped_and_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mut t = Transcript::create(dir.path(), "s1").unwrap();
        t.human("p1", "fix the bug").unwrap();
        t.assistant(
            "p1",
            &json!({"id": "msg_1", "model": "claude-opus-5-5", "stop_reason": "end_turn",
                "content": [{"type": "text", "text": "ok"}],
                "usage": {"input_tokens": 3, "output_tokens": 2}}),
        )
        .unwrap();
        t.meta("p1", &json!([{"type": "text", "text": "dizzi gate: ..."}]))
            .unwrap();
        let text = fs::read_to_string(t.path()).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0]["message"]["content"], "fix the bug");
        assert_eq!(lines[1]["type"], "assistant");
        let m = &lines[1]["message"];
        assert_eq!(m["content"][0]["text"], "ok");
        assert_eq!(m["model"], "claude-opus-5-5");
        assert_eq!(m["stop_reason"], "end_turn");
        assert_eq!(m["usage"]["output_tokens"], 2);
        assert_eq!(lines[2]["isMeta"], true);
        let mode = fs::metadata(t.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn a_background_process_is_a_system_entry() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = Transcript::create(dir.path(), "s1").unwrap();
        t.background(
            "p1",
            &crate::tools::BackgroundProcess {
                pid: 1234,
                command: "sweep.sh".into(),
            },
        )
        .unwrap();
        let line: Value = serde_json::from_str(&fs::read_to_string(t.path()).unwrap()).unwrap();
        assert_eq!(line["type"], "system");
        assert_eq!(line["subtype"], "dizzi_background");
        assert_eq!(line["pid"], 1234);
        assert_eq!(line["command"], "sweep.sh");
    }
}
