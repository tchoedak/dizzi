//! The human's prompts in a session, from a Claude Code transcript or a
//! Codex rollout, for the sleep digest (memory.md section 3). Host-injected
//! text (AGENTS.md blocks, environment context, command wrappers, hook
//! feedback, interruptions) is not a prompt.

use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    /// Unix seconds, from the line's RFC 3339 `timestamp`.
    pub at: i64,
    pub text: String,
}

/// Prompts in file order. Lines that fail to parse are skipped: a
/// transcript being written may end mid-line.
pub fn prompts(transcript: &str) -> Vec<Prompt> {
    transcript
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| {
            let text = claude_prompt(&v).or_else(|| codex_prompt(&v))?;
            let text = text.trim();
            if text.is_empty() || injected(text) {
                return None;
            }
            let at = v
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339)?;
            Some(Prompt {
                at,
                text: text.to_string(),
            })
        })
        .collect()
}

fn claude_prompt(v: &Value) -> Option<String> {
    if v.get("type")?.as_str()? != "user" {
        return None;
    }
    for flag in ["isMeta", "isSidechain", "isCompactSummary"] {
        if v.get(flag).and_then(Value::as_bool) == Some(true) {
            return None;
        }
    }
    text_of(v.get("message")?.get("content")?, "text")
}

fn codex_prompt(v: &Value) -> Option<String> {
    if v.get("type")?.as_str()? != "response_item" {
        return None;
    }
    let p = v.get("payload")?;
    if p.get("type")?.as_str()? != "message" || p.get("role")?.as_str()? != "user" {
        return None;
    }
    text_of(p.get("content")?, "input_text")
}

/// A string, or the text blocks of a list. A list holding a tool result is
/// a tool's output, not a prompt.
fn text_of(content: &Value, block: &str) -> Option<String> {
    if let Some(s) = content.as_str() {
        return Some(s.to_string());
    }
    let items = content.as_array()?;
    if items
        .iter()
        .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
    {
        return None;
    }
    let texts: Vec<&str> = items
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some(block))
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect();
    (!texts.is_empty()).then(|| texts.join("\n"))
}

fn injected(text: &str) -> bool {
    text.starts_with('<')
        || text.starts_with("# AGENTS.md instructions")
        || text.starts_with("[Request interrupted")
        || text.starts_with("Stop hook feedback")
        || text.starts_with("This session is being continued from a previous conversation")
}

/// `2026-11-19T17:59:31.155Z` or `...+02:00` to unix seconds.
pub fn parse_rfc3339(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, se) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let rest = s.get(19..)?;
    let rest = rest.trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let offset = match rest {
        "Z" | "z" => 0,
        o if o.len() == 6 => {
            let sign = match &o[..1] {
                "+" => 1,
                "-" => -1,
                _ => return None,
            };
            sign * (o.get(1..3)?.parse::<i64>().ok()? * 3600
                + o.get(4..6)?.parse::<i64>().ok()? * 60)
        }
        _ => return None,
    };
    Some(days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se - offset)
}

/// Unix seconds to `YYYY-MM-DD HH:MM` UTC.
pub fn format_utc(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        rem / 3600,
        rem % 3600 / 60
    )
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn timestamps_parse_to_unix_seconds() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339("2026-11-19T17:59:31.155Z"),
            Some(1_795_111_171)
        );
        assert_eq!(
            parse_rfc3339("2026-11-19T19:59:31+02:00"),
            Some(1_795_111_171)
        );
        assert_eq!(parse_rfc3339("2000-03-01T00:00:00Z"), Some(951_868_800));
        assert_eq!(parse_rfc3339("yesterday"), None);
        assert_eq!(format_utc(1_795_111_171), "2026-11-19 17:59");
        assert_eq!(format_utc(951_868_800), "2000-03-01 00:00");
        assert_eq!(format_utc(0), "1970-01-01 00:00");
    }

    #[test]
    fn human_prompts_are_read_from_both_hosts_and_injected_text_is_not() {
        let ts = "2026-11-19T17:59:31Z";
        let lines = [
            json!({"type": "user", "timestamp": ts, "message": {"content": "fix the flaky test"}}),
            json!({"type": "user", "timestamp": ts, "isMeta": true, "message": {"content": "meta"}}),
            json!({"type": "user", "timestamp": ts, "message": {"content": "<command-name>/clear</command-name>"}}),
            json!({"type": "user", "timestamp": ts, "message": {"content": [
                {"type": "tool_result", "content": "output"}]}}),
            json!({"type": "user", "timestamp": ts, "message": {"content": [
                {"type": "text", "text": "no, use the pool"}]}}),
            json!({"type": "assistant", "timestamp": ts, "message": {"content": "ok"}}),
            json!({"type": "response_item", "timestamp": ts, "payload": {"type": "message",
                "role": "user", "content": [{"type": "input_text", "text": "# AGENTS.md instructions for /r"}]}}),
            json!({"type": "response_item", "timestamp": ts, "payload": {"type": "message",
                "role": "user", "content": [{"type": "input_text", "text": "that's wrong, revert it"}]}}),
        ];
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        let got: Vec<String> = prompts(&format!("{text}{{\"partial"))
            .into_iter()
            .map(|p| p.text)
            .collect();
        assert_eq!(
            got,
            [
                "fix the flaky test",
                "no, use the pool",
                "that's wrong, revert it"
            ]
        );
    }
}
