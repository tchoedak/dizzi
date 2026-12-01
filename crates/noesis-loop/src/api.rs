//! ModelAdapter: the Messages API over raw HTTP (Rust has no official SDK).
//! Builds requests, retries what is retryable, and accounts tokens and cost.

use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};

use crate::interrupt::Interrupted;
use crate::sse::{Accumulator, Shown, StreamError};

pub const API_VERSION: &str = "2026-10-21";
/// Refusal fallbacks: on a policy decline the API reruns the request on a
/// fallback model it picks by category.
pub const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
/// Turn-scoped system messages (`clear_at: "next_user_message"`), which
/// carry the workspace header.
pub const CLEAR_AT_BETA: &str = "mid-conversation-system-clear-at-2026-08-21";
pub const DEFAULT_MODEL: &str = "claude-opus-5-5";
pub const DEFAULT_EFFORT: &str = "high";
/// Responses stream, so HTTP timeouts do not bound this: room for a long
/// turn without cutting it off.
pub const DEFAULT_MAX_TOKENS: u32 = 64_000;
/// The API sends a ping at least this often while a response streams, so a
/// longer silence means the connection is gone.
const READ_TIMEOUT: Duration = Duration::from_secs(300);
const RETRIES: u32 = 3;

/// Anything that answers a Messages request: the API, or a script in tests.
/// `on` is told what to show while the response arrives; the return value is
/// the whole message, as a non-streaming request would have returned it.
pub trait Model: Send + Sync {
    /// Sends one request, showing its events through `on`. Once `stop` is
    /// set, it gives up at the next event or retry with `Interrupted`, which
    /// closes the connection, so the API stops generating.
    fn send(&self, body: &Value, stop: &AtomicBool, on: &mut dyn FnMut(Shown)) -> Result<Value>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub model: String,
    pub effort: String,
    pub max_tokens: u32,
    /// The server-side web tools (search and fetch) are offered. Part of
    /// the tool list, so fixed for a session: changing it would drop the
    /// session's thinking.
    pub web: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            model: DEFAULT_MODEL.into(),
            effort: DEFAULT_EFFORT.into(),
            max_tokens: DEFAULT_MAX_TOKENS,
            web: true,
        }
    }
}

/// Models with the `_20260209` web tools, which filter what they fetch with
/// code before it enters the context (dynamic filtering).
pub fn supports_web(model: &str) -> bool {
    matches!(
        model,
        "claude-fable-5-2"
            | "claude-fable-5-1"
            | "claude-fable-5"
            | "claude-opus-5-5"
            | "claude-opus-5"
            | "claude-opus-4-8"
            | "claude-opus-4-7"
            | "claude-opus-4-6"
            | "claude-sonnet-5-5"
            | "claude-sonnet-5"
            | "claude-sonnet-4-6"
    )
}

/// The server-side web tools: the API runs them and returns their results
/// in the response, so nothing local executes.
pub fn web_tools() -> [Value; 2] {
    [
        json!({"type": "web_search_20260209", "name": "web_search"}),
        json!({"type": "web_fetch_20260209", "name": "web_fetch"}),
    ]
}

/// Models that accept `fallbacks: "default"`.
pub fn supports_fallbacks(model: &str) -> bool {
    matches!(
        model,
        "claude-fable-5-2"
            | "claude-fable-5-1"
            | "claude-opus-5-5"
            | "claude-opus-5"
            | "claude-sonnet-5-5"
    )
}

/// Models that accept `role: "system"` messages in `messages`, and with the
/// beta, `clear_at`. Elsewhere the header goes as a text block in the user
/// message, as the API docs advise.
pub fn supports_turn_scoped_system(model: &str) -> bool {
    matches!(
        model,
        "claude-fable-5-2"
            | "claude-fable-5-1"
            | "claude-fable-5"
            | "claude-opus-5-5"
            | "claude-opus-5"
            | "claude-opus-4-8"
            | "claude-sonnet-5-5"
            | "claude-haiku-5-5"
    )
}

/// The request body. History is sent as is: assistant content goes back
/// unchanged, thinking blocks included, so the history stays append-only.
pub fn request(s: &Settings, system: &str, tools: &Value, messages: &[Value]) -> Value {
    let mut body = json!({
        "model": s.model,
        "max_tokens": s.max_tokens,
        "system": [{"type": "text", "text": system}],
        "tools": tools,
        "messages": messages,
        "stream": true,
        "thinking": {"type": "adaptive"},
        "output_config": {"effort": s.effort},
        // Caches the longest stable prefix: the system prompt, tools and
        // history up to the last block.
        "cache_control": {"type": "ephemeral"},
    });
    if supports_fallbacks(&s.model) {
        body["fallbacks"] = json!("default");
    }
    body
}

pub struct Anthropic {
    agent: ureq::Agent,
    base: String,
    key: String,
}

impl Anthropic {
    /// `ANTHROPIC_API_KEY`, and `ANTHROPIC_BASE_URL` if set.
    pub fn from_env() -> Result<Self> {
        let key = std::env::var("ANTHROPIC_API_KEY")
            .ok()
            .filter(|k| !k.trim().is_empty())
            .ok_or_else(|| {
                anyhow!("ANTHROPIC_API_KEY is not set: noesis run calls the Messages API with your API key")
            })?;
        let base = std::env::var("ANTHROPIC_BASE_URL")
            .unwrap_or_else(|_| "https://api.anthropic.com".into())
            .trim_end_matches('/')
            .to_string();
        // No overall timeout: a long response streams for as long as it
        // takes. A silent connection is caught by the read timeout.
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(30))
            .timeout_read(READ_TIMEOUT)
            .build();
        Ok(Self { agent, base, key })
    }
}

impl Model for Anthropic {
    fn send(&self, body: &Value, stop: &AtomicBool, on: &mut dyn FnMut(Shown)) -> Result<Value> {
        let url = format!("{}/v1/messages", self.base);
        let mut attempt = 0;
        loop {
            if stop.load(Ordering::SeqCst) {
                return Err(Interrupted.into());
            }
            let res = self
                .agent
                .post(&url)
                .set("content-type", "application/json")
                .set("x-api-key", &self.key)
                .set("anthropic-version", API_VERSION)
                .set(
                    "anthropic-beta",
                    &format!("{FALLBACK_BETA},{CLEAR_AT_BETA}"),
                )
                .send_json(body.clone());
            let wait = match res {
                Ok(r) => match read_stream(r, stop, on) {
                    Ok(m) => return Ok(m),
                    Err(e) => {
                        if e.is::<Interrupted>() {
                            return Err(e);
                        }
                        let retryable =
                            e.downcast_ref::<StreamError>().is_some_and(|s| s.retryable);
                        if !retryable || attempt >= RETRIES {
                            return Err(e.context("read the API's response stream"));
                        }
                        on(Shown::Retry(format!("{e:#}")));
                        Duration::from_secs(1 << attempt)
                    }
                },
                Err(ureq::Error::Status(code, r)) => {
                    let retry_after = r
                        .header("retry-after")
                        .and_then(|v| v.trim().parse::<u64>().ok());
                    let should_retry = r.header("x-should-retry") != Some("false");
                    let text = r.into_string().unwrap_or_default();
                    let retryable =
                        (code == 429 || code == 408 || code == 409 || code >= 500) && should_retry;
                    if !retryable || attempt >= RETRIES {
                        bail!("the API returned {code}: {}", error_message(&text));
                    }
                    Duration::from_secs(retry_after.unwrap_or(1 << attempt).min(60))
                }
                Err(e) => {
                    if attempt >= RETRIES {
                        return Err(anyhow!(e).context("call the Messages API"));
                    }
                    Duration::from_secs(1 << attempt)
                }
            };
            attempt += 1;
            // The backoff ends early on an interrupt.
            let until = std::time::Instant::now() + wait;
            while std::time::Instant::now() < until && !stop.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

/// Reads a response's events as they arrive. A connection that drops
/// mid-stream is a retryable `StreamError`, as is a stream that stops
/// without `message_stop`.
fn read_stream(r: ureq::Response, stop: &AtomicBool, on: &mut dyn FnMut(Shown)) -> Result<Value> {
    let mut acc = Accumulator::default();
    for line in BufReader::new(r.into_reader()).lines() {
        if stop.load(Ordering::SeqCst) {
            return Err(Interrupted.into());
        }
        let line = line.map_err(|e| StreamError {
            message: format!("the connection broke mid-stream: {e}"),
            retryable: true,
        })?;
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let ev: Value = serde_json::from_str(data.trim())
            .map_err(|e| anyhow!("an event from the API is not JSON: {e}"))?;
        if let Some(s) = acc.feed(&ev)? {
            on(s);
        }
    }
    acc.finish()
}

/// The API's error message, or the raw body.
fn error_message(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
        .unwrap_or_else(|| body.chars().take(500).collect())
}

/// Tokens used, and their estimated cost where the model's price is known.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// The part of `cache_write` cached for an hour, at 2x input instead of
    /// 1.25x. Claude Code uses it; `noesis run` does not.
    pub cache_write_1h: u64,
    /// Server-side web searches, billed apart from tokens.
    pub web_searches: u64,
}

impl Usage {
    pub fn of(response: &Value) -> Usage {
        let u = &response["usage"];
        let n = |k: &str| u[k].as_u64().unwrap_or(0);
        Usage {
            input: n("input_tokens"),
            output: n("output_tokens"),
            cache_read: n("cache_read_input_tokens"),
            cache_write: n("cache_creation_input_tokens"),
            cache_write_1h: u["cache_creation"]["ephemeral_1h_input_tokens"]
                .as_u64()
                .unwrap_or(0),
            web_searches: u["server_tool_use"]["web_search_requests"]
                .as_u64()
                .unwrap_or(0),
        }
    }

    /// The context the response was made with: the input of its last
    /// sampling pass. When the API ran its own tool loop (web search), the
    /// top-level counts are summed over every pass, which is right for the
    /// bill but would overstate the context several times.
    pub fn context_of(response: &Value) -> u64 {
        let u = &response["usage"];
        let last = u["iterations"]
            .as_array()
            .and_then(|i| i.last())
            .unwrap_or(u);
        [
            "input_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
        ]
        .iter()
        .map(|k| last[*k].as_u64().unwrap_or(0))
        .sum()
    }

    pub fn add(&mut self, o: Usage) {
        self.input += o.input;
        self.output += o.output;
        self.cache_read += o.cache_read;
        self.cache_write += o.cache_write;
        self.cache_write_1h += o.cache_write_1h;
        self.web_searches += o.web_searches;
    }

    /// US dollars at first-party list prices (input, output, cache read per
    /// million tokens; cache writes at 1.25x input, 2x for an hour). Tokens only: web
    /// searches are counted, not priced. `None` for a model whose price is
    /// not listed here.
    pub fn dollars(&self, model: &str) -> Option<f64> {
        let (i, o, r) = match model {
            "claude-opus-5-5" => (4.0, 20.0, 0.20),
            "claude-sonnet-5-5" => (2.0, 10.0, 0.10),
            "claude-fable-5-2" => (8.0, 40.0, 0.20),
            _ => return None,
        };
        let m = 1_000_000.0;
        Some(
            self.input as f64 * i / m
                + self.output as f64 * o / m
                + self.cache_read as f64 * r / m
                + (self.cache_write - self.cache_write_1h.min(self.cache_write)) as f64 * i * 1.25
                    / m
                + self.cache_write_1h.min(self.cache_write) as f64 * i * 2.0 / m,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_carry_thinking_effort_caching_and_fallbacks_where_supported() {
        let tools = json!([]);
        let msgs = vec![json!({"role": "user", "content": "hi"})];
        let b = request(&Settings::default(), "sys", &tools, &msgs);
        assert_eq!(b["model"], "claude-opus-5-5");
        assert_eq!(b["stream"], true);
        assert_eq!(b["max_tokens"], 64_000);
        assert_eq!(b["thinking"]["type"], "adaptive");
        assert_eq!(b["output_config"]["effort"], "high");
        assert_eq!(b["cache_control"]["type"], "ephemeral");
        assert_eq!(b["fallbacks"], "default");
        assert_eq!(b["system"][0]["text"], "sys");
        let haiku = Settings {
            model: "claude-haiku-5-5".into(),
            ..Settings::default()
        };
        assert!(request(&haiku, "s", &tools, &msgs)
            .get("fallbacks")
            .is_none());
        assert!(supports_turn_scoped_system("claude-opus-5-5"));
        assert!(!supports_turn_scoped_system("claude-sonnet-5"));
    }

    #[test]
    fn usage_adds_and_prices() {
        let mut u = Usage::of(
            &json!({"usage": {"input_tokens": 1_000_000, "output_tokens": 100_000,
            "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}}),
        );
        let searched = Usage::of(&json!({"usage": {"input_tokens": 1,
            "server_tool_use": {"web_search_requests": 2}}}));
        assert_eq!(searched.web_searches, 2);
        let looped = json!({"usage": {"input_tokens": 121, "cache_read_input_tokens": 15727,
            "cache_creation_input_tokens": 8972, "iterations": [
                {"input_tokens": 117, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 7566},
                {"input_tokens": 2, "cache_read_input_tokens": 8161, "cache_creation_input_tokens": 811}]}});
        assert_eq!(Usage::context_of(&looped), 8974);
        assert_eq!(Usage::of(&looped).cache_read, 15727);
        let plain = json!({"usage": {"input_tokens": 5, "cache_read_input_tokens": 10,
            "cache_creation_input_tokens": 1}});
        assert_eq!(Usage::context_of(&plain), 16);
        u.add(Usage {
            cache_read: 1_000_000,
            ..Usage::default()
        });
        let d = u.dollars("claude-opus-5-5").unwrap();
        assert!((d - (4.0 + 2.0 + 0.2)).abs() < 1e-9, "{d}");
        assert_eq!(u.dollars("some-other-model"), None);
        assert_eq!(
            error_message(r#"{"error": {"message": "bad key"}}"#),
            "bad key"
        );
    }
}
