//! `dizzi run --resume`: a session rebuilt from its transcript. Pure. The
//! history is replayed through the same `History` methods the live loop
//! used, from the entries it wrote, so the next request extends the last one
//! byte for byte: the prompt cache still hits and the earlier thinking is
//! still accepted. A transcript that does not replay exactly is refused, not
//! patched.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;

use crate::api::{spend, Provider, Settings, Spent, Usage};
use crate::header::Ledger;
use crate::history::History;

#[derive(Debug, Clone)]
pub struct Resumed {
    pub session_id: String,
    pub system: String,
    pub settings: Settings,
    /// The workspace root the session ran in.
    pub cwd: String,
    pub history: History,
    pub ledger: Ledger,
    pub total: Usage,
    /// `total` by model.
    pub spent: Vec<Spent>,
    /// The MCP tools the session started with; it offers exactly these.
    pub mcp: Vec<crate::mcp::McpTool>,
    /// Human prompts so far.
    pub prompts: usize,
    pub last_prompt: Option<String>,
}

/// The `dizzi_session` entry, if `line` is one: (session id, cwd).
pub fn session_line(line: &str) -> Option<(String, String)> {
    let e: Value = serde_json::from_str(line).ok()?;
    (dizzi_contracts::entry_kind(&e) == Some("session")).then(|| {
        (
            e["sessionId"].as_str().unwrap_or_default().to_string(),
            e["cwd"].as_str().unwrap_or_default().to_string(),
        )
    })
}

/// The settings a `session` or `settings` entry records.
fn settings_of(e: &Value) -> Result<Settings> {
    let text = |k: &str| {
        e[k].as_str()
            .map(str::to_string)
            .ok_or_else(|| anyhow!("the entry has no {k}"))
    };
    Ok(Settings {
        // Sessions recorded before providers existed all ran on Anthropic.
        provider: match e.get("provider") {
            None => Provider::Anthropic,
            Some(p) => p
                .as_str()
                .ok_or_else(|| anyhow!("the entry's provider is not text"))?
                .parse()?,
        },
        model: text("model")?,
        effort: text("effort")?.parse()?,
        max_tokens: e["maxTokens"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| anyhow!("the entry has no maxTokens"))?,
        // Sessions recorded before the web tools existed were sent without
        // them.
        web: e["web"].as_bool().unwrap_or(false),
    })
}

pub fn replay(transcript: &str) -> Result<Resumed> {
    let mut lines = transcript
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.is_empty());
    let (_, first) = lines
        .next()
        .ok_or_else(|| anyhow!("the transcript is empty"))?;
    let start: Value = serde_json::from_str(first).context("line 1")?;
    if dizzi_contracts::entry_kind(&start) != Some("session") {
        bail!("the transcript has no session entry; it was written before dizzi run could resume");
    }
    let text = |k: &str| {
        start[k]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| anyhow!("the session entry has no {k}"))
    };
    let settings = settings_of(&start)?;
    let mut r = Resumed {
        session_id: text("sessionId")?,
        system: text("system")?,
        cwd: text("cwd")?,
        history: History::new(settings.caps().turn_scoped_system),
        settings,
        ledger: Ledger::default(),
        total: Usage::default(),
        spent: Vec::new(),
        // Sessions recorded before MCP existed had none.
        mcp: match start.get("mcp") {
            None => Vec::new(),
            Some(m) => {
                serde_json::from_value(m.clone()).context("the session entry's MCP tools")?
            }
        },
        prompts: 0,
        last_prompt: None,
    };
    for (i, line) in lines {
        let n = i + 1;
        let e: Value = serde_json::from_str(line).with_context(|| format!("line {n}"))?;
        let message = &e["message"];
        match (e["type"].as_str(), dizzi_contracts::entry_kind(&e)) {
            (Some("user"), _) if e["isMeta"] == true => {
                let recorded = &message["content"];
                let blocks = recorded
                    .as_array()
                    .cloned()
                    .ok_or_else(|| anyhow!("line {n}: a meta entry without blocks"))?;
                let sent = r.history.meta(blocks);
                if &sent != recorded {
                    bail!("line {n}: the message does not replay as it was sent");
                }
            }
            (Some("user"), _) => {
                let prompt = message["content"]
                    .as_str()
                    .ok_or_else(|| anyhow!("line {n}: a prompt that is not text"))?;
                r.history.human(prompt);
                r.ledger.human_turn(prompt);
                r.prompts += 1;
                r.last_prompt = Some(prompt.to_string());
            }
            (Some("system"), Some("header")) => {
                let header = e["content"]
                    .as_str()
                    .ok_or_else(|| anyhow!("line {n}: a header without text"))?;
                r.history
                    .header(header)
                    .with_context(|| format!("line {n}"))?;
                r.ledger = serde_json::from_value(e["ledger"].clone())
                    .with_context(|| format!("line {n}: the header's ledger"))?;
            }
            (Some("assistant"), _) => {
                r.history.assistant(message["content"].clone());
                let u = Usage::of(message);
                r.ledger.context(Usage::context_of(message));
                r.total.add(u);
                spend(&mut r.spent, &r.settings, u);
            }
            (Some("system"), Some("settings")) => {
                r.settings = settings_of(&e).with_context(|| format!("line {n}"))?;
                r.history
                    .set_turn_scoped(r.settings.caps().turn_scoped_system);
            }
            (Some("system"), Some("nap")) => {
                r.history = History::new(r.settings.caps().turn_scoped_system);
                r.ledger.context(0);
            }
            // Gated outputs and anything newer: not part of the conversation.
            _ => {}
        }
    }
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_transcript_without_a_session_entry_is_refused() {
        let old = r#"{"type":"user","message":{"role":"user","content":"hi"}}"#;
        let e = replay(old).unwrap_err().to_string();
        assert!(e.contains("before dizzi run could resume"), "{e}");
        assert!(replay("").is_err());
    }

    #[test]
    fn the_provider_is_read_and_sessions_from_before_it_are_anthropic() {
        let start = |extra: &str| {
            format!(
                r#"{{"type":"system","subtype":"dizzi_session","sessionId":"s","system":"sys","model":"claude-opus-5-5","effort":"high","maxTokens":64000,"cwd":"/w"{extra}}}"#
            )
        };
        let old = replay(&start("")).unwrap();
        assert_eq!(old.settings.provider, Provider::Anthropic);
        assert_eq!(old.settings.effort, crate::api::Effort::High);
        let new = replay(&start(r#","provider":"anthropic""#)).unwrap();
        assert_eq!(new.settings, old.settings);
        let e = format!(
            "{:#}",
            replay(&start(r#","provider":"Not Valid""#)).unwrap_err()
        );
        assert!(e.contains("not a provider name"), "{e}");
        let chat = replay(&start(r#","provider":"ollama""#)).unwrap();
        assert_eq!(chat.settings.provider, Provider::Chat("ollama".into()));
        assert!(!chat.settings.caps().turn_scoped_system);
        let bad = start("").replace(r#""high""#, r#""turbo""#);
        assert!(replay(&bad).is_err());
    }

    #[test]
    fn a_meta_entry_that_does_not_replay_is_refused() {
        let t = [
            r#"{"type":"system","subtype":"dizzi_session","sessionId":"s","system":"sys","model":"claude-opus-5-5","effort":"high","maxTokens":64000,"cwd":"/w"}"#,
            r#"{"type":"user","message":{"role":"user","content":"go"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"bash","input":{}}]}}"#,
            // The call's result is missing, so the replay adds a "not run" one.
            r#"{"type":"user","isMeta":true,"message":{"role":"user","content":[{"type":"text","text":"x"}]}}"#,
        ]
        .join("\n");
        let e = format!("{:#}", replay(&t).unwrap_err());
        assert!(e.contains("line 4"), "{e}");
    }
}
