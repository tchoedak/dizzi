//! HookEntry for Claude Code `UserPromptSubmit`: captures `fb:` prompts as
//! feedback and blocks them from reaching the model (verified 2026-11-17).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use noesis_client::{ClientError, DaemonClient};
use noesis_contracts::{
    paths, rpc, CreateFeedbackResult, FeedbackAnchor, FeedbackSource, NewFeedback,
};
use serde::Deserialize;

pub const PREFIX: &str = "fb:";
const USAGE: &str = "usage: fb: [^N] <comment>  (^N anchors N turns back, default 1)";

#[derive(Debug, Deserialize)]
struct PromptSubmitInput {
    prompt: String,
    session_id: Option<String>,
    transcript_path: Option<String>,
    cwd: Option<String>,
}

/// `None` when the prompt is not feedback; otherwise the parsed
/// `(turns_back, comment)` or a user-facing error.
pub fn parse_fb_prompt(prompt: &str) -> Option<Result<(u32, String), String>> {
    let rest = prompt.trim_start().strip_prefix(PREFIX)?;
    let (turns, rest) = match rest.strip_prefix('^') {
        Some(r) => {
            let digits: String = r.chars().take_while(char::is_ascii_digit).collect();
            match digits.parse::<u32>() {
                Ok(n) if n > 0 => (n, &r[digits.len()..]),
                _ => return Some(Err(format!("expected a positive number after ^. {USAGE}"))),
            }
        }
        None => (1, rest),
    };
    let comment = rest.trim();
    if comment.is_empty() {
        return Some(Err(format!("empty feedback. {USAGE}")));
    }
    Some(Ok((turns, comment.to_string())))
}

fn block(reason: &str) -> String {
    serde_json::json!({ "decision": "block", "reason": reason }).to_string()
}

/// Returns the hook's stdout, or `None` to let the prompt through untouched.
pub fn prompt_submit(input: &str, home: &Path, client: &DaemonClient) -> Result<Option<String>> {
    let input: PromptSubmitInput =
        serde_json::from_str(input).context("parse UserPromptSubmit input")?;
    let (turns_back, comment) = match parse_fb_prompt(&input.prompt) {
        None => return Ok(None),
        Some(Err(msg)) => return Ok(Some(block(&format!("noesis: {msg}")))),
        Some(Ok(v)) => v,
    };
    let anchor = match (input.transcript_path, input.session_id) {
        (Some(transcript_path), Some(session_id)) => FeedbackAnchor::ClaudeTranscript {
            transcript_path,
            session_id,
            turns_back,
        },
        _ => FeedbackAnchor::Unanchored,
    };
    let new = NewFeedback {
        comment,
        anchor,
        cwd: input.cwd,
        source: FeedbackSource::Hook,
    };
    let reason = match client.call::<_, CreateFeedbackResult>(rpc::FEEDBACK_CREATE, &new) {
        Ok(res) => {
            let mut r = format!(
                "noesis: feedback {} recorded ({} events anchored). Track it with `noesis fb show {}`.",
                res.note.id, res.note.anchored_entries, res.note.id
            );
            for w in res.warnings {
                r.push_str(&format!(" Warning: {w}."));
            }
            r
        }
        Err(ClientError::Unreachable { .. }) => match save_to_outbox(home, &new) {
            Ok(p) => format!(
                "noesis: noesisd is not running; feedback saved to {} and will be delivered when it starts.",
                p.display()
            ),
            Err(e) => format!("noesis: noesisd is not running and saving the note failed: {e:#}"),
        },
        Err(e) => format!("noesis: failed to record feedback: {e}"),
    };
    Ok(Some(block(&reason)))
}

fn save_to_outbox(home: &Path, new: &NewFeedback) -> Result<PathBuf> {
    let dir = paths::outbox_dir(home);
    fs::create_dir_all(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is before 1970")
        .as_nanos();
    let path = dir.join(format!("{nanos}-{}.json", std::process::id()));
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("create {}", path.display()))?;
    f.write_all(serde_json::to_string(new)?.as_bytes())?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_feedback_prompts_pass_through() {
        assert!(parse_fb_prompt("fix the bug").is_none());
        assert!(parse_fb_prompt("please fb: no").is_none());
    }

    #[test]
    fn parses_comment_and_turns_back() {
        assert_eq!(
            parse_fb_prompt("fb: too chatty"),
            Some(Ok((1, "too chatty".into())))
        );
        assert_eq!(
            parse_fb_prompt("  fb:^3 slow"),
            Some(Ok((3, "slow".into())))
        );
    }

    #[test]
    fn rejects_empty_and_bad_turns() {
        assert!(matches!(parse_fb_prompt("fb:   "), Some(Err(_))));
        assert!(matches!(parse_fb_prompt("fb:^ x"), Some(Err(_))));
        assert!(matches!(parse_fb_prompt("fb:^0 x"), Some(Err(_))));
    }
}
