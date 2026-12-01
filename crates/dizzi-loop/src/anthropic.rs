//! The Anthropic provider: the Messages API over raw HTTP (Rust has no
//! official SDK). The conversation is already in this API's shape, so the
//! request is the history as it is; this module adds what is Anthropic's
//! own (thinking, effort, caching, fallbacks, the beta headers), retries
//! what is retryable, and knows which models have which features.

use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};

use crate::api::{Caps, Model, Request};
use crate::interrupt::Interrupted;
use crate::sse::{Accumulator, Shown, StreamError};

pub const API_VERSION: &str = "2026-10-21";
/// Refusal fallbacks: on a policy decline the API reruns the request on a
/// fallback model it picks by category.
pub const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
/// Turn-scoped system messages (`clear_at: "next_user_message"`), which
/// carry the workspace header.
pub const CLEAR_AT_BETA: &str = "mid-conversation-system-clear-at-2026-08-21";
/// The API sends a ping at least this often while a response streams, so a
/// longer silence means the connection is gone.
const READ_TIMEOUT: Duration = Duration::from_secs(300);
const RETRIES: u32 = 3;

/// What `model` can do on this API.
pub fn caps(model: &str) -> Caps {
    Caps {
        web: supports_web(model),
        turn_scoped_system: supports_turn_scoped_system(model),
    }
}

/// Models with the `_20260209` web tools, which filter what they fetch with
/// code before it enters the context (dynamic filtering).
fn supports_web(model: &str) -> bool {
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
fn supports_fallbacks(model: &str) -> bool {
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
fn supports_turn_scoped_system(model: &str) -> bool {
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
pub fn body(r: &Request) -> Value {
    let s = r.settings;
    let mut tools = r.tools.clone();
    if s.web {
        if let Some(t) = tools.as_array_mut() {
            t.extend(web_tools());
        }
    }
    let mut body = json!({
        "model": s.model,
        "max_tokens": s.max_tokens,
        "system": [{"type": "text", "text": r.system}],
        "tools": tools,
        "messages": r.messages,
        "stream": true,
        "thinking": {"type": "adaptive"},
        "output_config": {"effort": s.effort.as_str()},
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
                anyhow!("ANTHROPIC_API_KEY is not set: dizzi run calls the Messages API with your API key")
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
    fn send(&self, req: &Request, stop: &AtomicBool, on: &mut dyn FnMut(Shown)) -> Result<Value> {
        let url = format!("{}/v1/messages", self.base);
        let body = body(req);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Settings;

    fn req<'a>(s: &'a Settings, tools: &'a Value, msgs: &'a [Value]) -> Request<'a> {
        Request {
            settings: s,
            system: "sys",
            tools,
            messages: msgs,
        }
    }

    #[test]
    fn requests_carry_thinking_effort_caching_and_fallbacks_where_supported() {
        let tools = json!([]);
        let msgs = vec![json!({"role": "user", "content": "hi"})];
        let b = body(&req(&Settings::default(), &tools, &msgs));
        assert_eq!(b["model"], "claude-opus-5-5");
        assert_eq!(b["stream"], true);
        assert_eq!(b["max_tokens"], 64_000);
        assert_eq!(b["thinking"]["type"], "adaptive");
        assert_eq!(b["output_config"]["effort"], "high");
        assert_eq!(b["cache_control"]["type"], "ephemeral");
        assert_eq!(b["fallbacks"], "default");
        assert_eq!(b["system"][0]["text"], "sys");
        let names: Vec<&str> = b["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(names, ["web_search", "web_fetch"]);
        let haiku = Settings {
            model: "claude-haiku-5-5".into(),
            web: false,
            ..Settings::default()
        };
        let b = body(&req(&haiku, &tools, &msgs));
        assert!(b.get("fallbacks").is_none());
        assert_eq!(b["tools"], json!([]));
        assert!(caps("claude-opus-5-5").turn_scoped_system);
        assert!(!caps("claude-sonnet-5").turn_scoped_system);
        assert!(!caps("claude-haiku-5-5").web);
    }

    #[test]
    fn error_bodies_give_their_message() {
        assert_eq!(
            error_message(r#"{"error": {"message": "bad key"}}"#),
            "bad key"
        );
        assert_eq!(error_message("plain"), "plain");
    }
}
