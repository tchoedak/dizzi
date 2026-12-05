//! One run of one arm on one task, and what its transcript or JSON output
//! says it used.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// What is compared. Every `dizzi run` arm runs without dizzid and
/// without review, and Claude Code runs with dizzi's hooks off, so the arms
/// differ only in the loop and the mechanism toggled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Arm {
    Full,
    NoHeader,
    NoGating,
    Claude,
}

impl Arm {
    pub const ALL: [Arm; 4] = [Arm::Full, Arm::NoHeader, Arm::NoGating, Arm::Claude];

    pub fn as_str(self) -> &'static str {
        match self {
            Arm::Full => "full",
            Arm::NoHeader => "no-header",
            Arm::NoGating => "no-gating",
            Arm::Claude => "claude",
        }
    }

    pub fn parse(s: &str) -> Option<Arm> {
        Arm::ALL.into_iter().find(|a| a.as_str() == s)
    }

    /// The `dizzi run` flags for the arm; `None` for Claude Code.
    pub fn dizzi_flags(self) -> Option<Vec<&'static str>> {
        let base = vec!["--no-daemon", "--no-review"];
        match self {
            Arm::Full => Some(base),
            Arm::NoHeader => Some([base, vec!["--no-header"]].concat()),
            Arm::NoGating => Some([base, vec!["--no-gating"]].concat()),
            Arm::Claude => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    /// The suite passed with the task's tests untouched.
    Solved,
    /// The suite failed.
    Failed,
    /// The agent changed, deleted or added to the task's test files. Never
    /// counted as solved, whatever the suite said.
    Tampered,
    /// The agent was stopped at the time limit.
    Timeout,
    /// The arm could not run (a crash, an API error). Not a task failure:
    /// the report counts these apart.
    Error,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    pub task: String,
    pub arm: Arm,
    pub rep: u32,
    pub outcome: Outcome,
    pub model: String,
    /// Dollars at list price; `None` when the arm did not say.
    pub cost_usd: Option<f64>,
    /// Model requests (`dizzi run`) or turns (Claude Code).
    pub requests: u32,
    pub usage: Tokens,
    /// Tool output characters produced and admitted to the conversation;
    /// `None` for Claude Code, whose transcript is not read.
    pub tool_raw: Option<u64>,
    pub tool_admitted: Option<u64>,
    pub wall_secs: f64,
    /// Why, for anything but `Solved`: the suite's last lines, the error.
    pub detail: String,
    /// When it ran, unix seconds.
    pub at: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

impl Tokens {
    fn of(u: &Value) -> Tokens {
        let n = |k: &str| u[k].as_u64().unwrap_or(0);
        Tokens {
            input: n("input_tokens"),
            output: n("output_tokens"),
            cache_read: n("cache_read_input_tokens"),
            cache_write: n("cache_creation_input_tokens"),
        }
    }

    fn add(&mut self, o: Tokens) {
        self.input += o.input;
        self.output += o.output;
        self.cache_read += o.cache_read;
        self.cache_write += o.cache_write;
    }
}

/// Dollars per million tokens, for hosts dizzi's built-in prices do not
/// cover. A Chat Completions model from `~/.dizzi/providers.toml` is priced
/// here, so a bench budget can be enforced without a change to dizzi-loop.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    /// Defaults to the input price.
    pub cache_read: Option<f64>,
}

/// The cost of one run's tokens at list price; `None` when the model is not
/// listed, so a run must never read as free. Anthropic's first-party models
/// (the table `Usage::dollars` prices) are built in, so an API sweep has a
/// budget before any `prices` entry; a Chat host's own table wins when it
/// lists the same name.
pub fn cost_usd(t: &Tokens, model: &str, prices: &BTreeMap<String, Price>) -> Option<f64> {
    let m = 1_000_000.0;
    match model {
        "claude-opus-5-5" => Some(
            t.input as f64 * 4.0 / m
                + t.output as f64 * 20.0 / m
                + t.cache_read as f64 * 0.20 / m
                + t.cache_write as f64 * 5.0 / m,
        ),
        "claude-sonnet-5-5" => Some(
            t.input as f64 * 2.0 / m
                + t.output as f64 * 10.0 / m
                + t.cache_read as f64 * 0.10 / m
                + t.cache_write as f64 * 2.5 / m,
        ),
        "claude-fable-5-2" => Some(
            t.input as f64 * 8.0 / m
                + t.output as f64 * 40.0 / m
                + t.cache_read as f64 * 0.20 / m
                + t.cache_write as f64 * 10.0 / m,
        ),
        _ => {
            let p = prices.get(model)?;
            Some(
                t.input as f64 * p.input / m
                    + t.output as f64 * p.output / m
                    + t.cache_read as f64 * p.cache_read.unwrap_or(p.input) / m
                    + t.cache_write as f64 * p.input / m,
            )
        }
    }
}

/// `name` as one safe path component under `~/.dizzi/bench/`: no
/// separators, no `..`, not empty. Names the user controls (a model, a repo
/// name, a task id) become directory names; one with `../` in it must fail
/// loudly, never resolve outside the bench root.
pub fn safe_component(name: &str) -> Result<&str, String> {
    let bad = |why: &str| Err(format!("{name:?} {why}"));
    if name.is_empty() {
        return bad("is empty");
    }
    if name == "." || name == ".." {
        return bad("is a relative path name");
    }
    if name.contains(['/', '\\', '\0']) {
        return bad("holds a path separator");
    }
    Ok(name)
}

/// What a `dizzi run` transcript says a run used.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TranscriptMetrics {
    pub model: Option<String>,
    pub requests: u32,
    pub usage: Tokens,
    pub tool_raw: u64,
    pub tool_admitted: u64,
}

fn chars(v: &Value) -> u64 {
    match v {
        Value::String(s) => s.chars().count() as u64,
        Value::Array(a) => a.iter().map(|b| chars(&b["text"])).sum(),
        _ => 0,
    }
}

/// Reads a `dizzi run` transcript: each response's usage, the tool results
/// as admitted, and the gate's records of what it held back. Lines that are
/// not JSON are an error: a damaged transcript must not read as a cheap run.
pub fn transcript_metrics(jsonl: &str) -> Result<TranscriptMetrics, String> {
    let mut m = TranscriptMetrics::default();
    for (i, line) in jsonl
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
    {
        let e: Value =
            serde_json::from_str(line).map_err(|err| format!("line {}: {err}", i + 1))?;
        match e["type"].as_str() {
            Some("assistant") => {
                m.requests += 1;
                m.usage.add(Tokens::of(&e["message"]["usage"]));
                if let Some(model) = e["message"]["model"].as_str().filter(|s| !s.is_empty()) {
                    m.model = Some(model.to_string());
                }
            }
            Some("user") => {
                if let Some(blocks) = e["message"]["content"].as_array() {
                    for b in blocks.iter().filter(|b| b["type"] == "tool_result") {
                        m.tool_admitted += chars(&b["content"]);
                    }
                }
            }
            Some("system") if dizzi_contracts::entry_kind(&e) == Some("gated") => {
                let n = |k: &str| e[k].as_u64().unwrap_or(0);
                m.tool_raw += n("rawChars").saturating_sub(n("admittedChars"));
            }
            _ => {}
        }
    }
    m.tool_raw += m.tool_admitted;
    Ok(m)
}

/// What `claude -p --output-format json` printed: cost, turns and usage.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeMetrics {
    pub cost_usd: Option<f64>,
    pub turns: u32,
    pub usage: Tokens,
    pub is_error: bool,
    pub result: String,
}

pub fn claude_metrics(stdout: &str) -> Result<ClaudeMetrics, String> {
    // The JSON result is the last line; anything before it is not ours.
    let line = stdout
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with('{'))
        .ok_or("claude printed no JSON result")?;
    let v: Value = serde_json::from_str(line).map_err(|e| format!("claude's result: {e}"))?;
    Ok(ClaudeMetrics {
        cost_usd: v["total_cost_usd"].as_f64(),
        turns: v["num_turns"].as_u64().unwrap_or(0) as u32,
        usage: Tokens::of(&v["usage"]),
        is_error: v["is_error"].as_bool().unwrap_or(false) || v["subtype"] != "success",
        result: v["result"].as_str().unwrap_or_default().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn arms_parse_and_carry_their_flags() {
        for a in Arm::ALL {
            assert_eq!(Arm::parse(a.as_str()), Some(a));
        }
        assert_eq!(Arm::parse("nope"), None);
        assert_eq!(
            Arm::Full.dizzi_flags().unwrap(),
            vec!["--no-daemon", "--no-review"]
        );
        assert!(Arm::NoGating
            .dizzi_flags()
            .unwrap()
            .contains(&"--no-gating"));
        assert_eq!(Arm::Claude.dizzi_flags(), None);
        assert_eq!(
            serde_json::to_string(&Arm::NoHeader).unwrap(),
            "\"no-header\""
        );
    }

    #[test]
    fn a_transcript_gives_requests_tokens_and_tool_output_both_ways() {
        let lines = [
            json!({"type": "user", "message": {"role": "user", "content": "go"}}),
            json!({"type": "system", "subtype": "dizzi_header", "content": "h"}),
            json!({"type": "assistant", "message": {"model": "claude-opus-5-5", "content": [],
                "usage": {"input_tokens": 100, "output_tokens": 20, "cache_read_input_tokens": 1000, "cache_creation_input_tokens": 50}}}),
            json!({"type": "system", "subtype": "dizzi_gated", "rule": "repeat-run", "rawChars": 5000, "admittedChars": 300}),
            json!({"type": "user", "isMeta": true, "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "x".repeat(300)},
                {"type": "tool_result", "tool_use_id": "t2", "content": "abcd"},
                {"type": "text", "text": "dizzi memory: not tool output"}]}}),
            json!({"type": "assistant", "message": {"model": "claude-opus-5-5", "content": [],
                "usage": {"input_tokens": 10, "output_tokens": 5, "cache_read_input_tokens": 1100, "cache_creation_input_tokens": 0}}}),
        ];
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        let m = transcript_metrics(&text).unwrap();
        assert_eq!(m.requests, 2);
        assert_eq!(m.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(
            m.usage,
            Tokens {
                input: 110,
                output: 25,
                cache_read: 2100,
                cache_write: 50
            }
        );
        assert_eq!((m.tool_admitted, m.tool_raw), (304, 5004));
        assert!(transcript_metrics("{not json\n")
            .unwrap_err()
            .starts_with("line 1"));
    }

    #[test]
    fn claude_code_s_json_result_is_read_and_its_absence_is_an_error() {
        let out = format!(
            "some warning\n{}\n",
            json!({"type": "result", "subtype": "success", "is_error": false, "num_turns": 7,
                "total_cost_usd": 0.42, "result": "Done.",
                "usage": {"input_tokens": 12, "output_tokens": 900, "cache_read_input_tokens": 40000, "cache_creation_input_tokens": 3000}})
        );
        let m = claude_metrics(&out).unwrap();
        assert_eq!((m.turns, m.cost_usd, m.is_error), (7, Some(0.42), false));
        assert_eq!(m.usage.cache_read, 40000);
        assert!(claude_metrics("Error: not logged in").is_err());
        let failed =
            json!({"type": "result", "subtype": "error_max_turns", "is_error": false}).to_string();
        assert!(claude_metrics(&failed).unwrap().is_error);
    }

    #[test]
    fn an_empty_host_model_name_keeps_the_requested_model() {
        let lines = [
            json!({"type": "assistant", "message": {"model": "", "content": [],
                "usage": {"input_tokens": 10, "output_tokens": 5}}}),
        ];
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        let m = transcript_metrics(&text).unwrap();
        assert_eq!((m.requests, m.model.as_deref()), (1, None));
    }

    #[test]
    fn tokens_are_priced_for_built_in_and_listed_models_only() {
        let mut prices = BTreeMap::new();
        prices.insert(
            "glm-5.3-flash".to_string(),
            Price {
                input: 0.15,
                output: 0.50,
                cache_read: Some(0.03),
            },
        );
        let t = Tokens {
            input: 100_000,
            output: 10_000,
            cache_read: 1_000_000,
            cache_write: 0,
        };
        // Anthropic's built-in table.
        let opus = cost_usd(&t, "claude-opus-5-5", &prices).unwrap();
        assert!(
            (opus - (0.10 * 4.0 + 10.0 * 20.0 / 1000.0 + 0.20)).abs() < 1e-9,
            "{opus}"
        );
        // A listed Chat host's own prices.
        let glm = cost_usd(&t, "glm-5.3-flash", &prices).unwrap();
        assert!(
            (glm - (0.10 * 0.15 + 10.0 * 0.50 / 1000.0 + 0.03)).abs() < 1e-9,
            "{glm}"
        );
        // An unlisted model never reads as free.
        assert_eq!(cost_usd(&t, "mystery", &prices), None);
        // A listed model with no cache price pays the input price there.
        prices.insert(
            "listed".to_string(),
            Price {
                input: 1.0,
                output: 2.0,
                cache_read: None,
            },
        );
        let cheap = cost_usd(&Tokens::default(), "listed", &prices).unwrap();
        assert_eq!(cheap, 0.0);
    }

    #[test]
    fn first_party_anthropic_models_are_priced_without_a_table() {
        let t = Tokens {
            input: 100_000,
            output: 10_000,
            cache_read: 1_000_000,
            cache_write: 0,
        };
        let empty = BTreeMap::new();
        let sonnet = cost_usd(&t, "claude-sonnet-5-5", &empty).unwrap();
        assert!(
            (sonnet - (0.10 * 2.0 + 10.0 * 10.0 / 1000.0 + 0.10)).abs() < 1e-9,
            "{sonnet}"
        );
        let fable = cost_usd(&t, "claude-fable-5-2", &empty).unwrap();
        assert!(
            (fable - (0.10 * 8.0 + 10.0 * 40.0 / 1000.0 + 0.20)).abs() < 1e-9,
            "{fable}"
        );
        // An unlisted model still never reads as free.
        assert_eq!(cost_usd(&t, "claude-haiku-9-9", &empty), None);
    }

    #[test]
    fn user_names_as_paths_reject_separators_and_relative_names() {
        assert_eq!(safe_component("claude-opus-5-5"), Ok("claude-opus-5-5"));
        assert_eq!(
            safe_component("ollama:glm-5.3-flash"),
            Ok("ollama:glm-5.3-flash")
        );
        assert!(safe_component("../victim").is_err());
        assert!(safe_component("/victim").is_err());
        assert!(safe_component("..").is_err());
        assert!(safe_component(".").is_err());
        assert!(safe_component("").is_err());
        assert!(safe_component("a/b").is_err());
        assert!(safe_component("a\\b").is_err());
    }
}
