//! The Anthropic provider: the Messages API over raw HTTP (Rust has no
//! official SDK). The conversation is already in this API's shape, so the
//! request is the history as it is; this module adds what is Anthropic's
//! own (thinking, effort, caching, fallbacks, the beta headers) and knows
//! which models have which features. Retries are `http`'s.

use std::borrow::Cow;
use std::sync::atomic::AtomicBool;

use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use crate::api::{Caps, Model, Request};
use crate::http;
use crate::sse::{Accumulator, Shown};

pub const API_VERSION: &str = "2026-10-21";
/// Refusal fallbacks: on a policy decline the API reruns the request on a
/// fallback model it picks by category.
pub const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
/// Turn-scoped system messages (`clear_at: "next_user_message"`), which
/// carry the workspace header.
pub const CLEAR_AT_BETA: &str = "mid-conversation-system-clear-at-2026-08-21";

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

/// The history as this API takes it: what another provider made that it
/// cannot (`reasoning` blocks, arguments that were not JSON) is left out or
/// wrapped. Borrowed, so sent byte for byte, when there is none. Thinking
/// from another Claude model stays: the API itself drops what the model
/// cannot read, and stripping it would lose it for a switch back.
pub fn native(messages: &[Value]) -> Cow<'_, [Value]> {
    let foreign = |b: &Value| {
        b["type"] == crate::chat::REASONING || (b["type"] == "tool_use" && !b["input"].is_object())
    };
    let any = messages
        .iter()
        .filter(|m| m["role"] == "assistant")
        .any(|m| {
            m["content"]
                .as_array()
                .is_some_and(|c| c.iter().any(foreign))
        });
    if !any {
        return Cow::Borrowed(messages);
    }
    Cow::Owned(
        messages
            .iter()
            .map(|m| {
                let Some(blocks) = m["content"].as_array().filter(|_| m["role"] == "assistant")
                else {
                    return m.clone();
                };
                let mut kept: Vec<Value> = blocks
                    .iter()
                    .filter(|b| b["type"] != crate::chat::REASONING)
                    .map(|b| {
                        if b["type"] == "tool_use" && !b["input"].is_object() {
                            let mut b = b.clone();
                            b["input"] = json!({"unparsed_arguments": b["input"]});
                            b
                        } else {
                            b.clone()
                        }
                    })
                    .collect();
                if kept.is_empty() {
                    kept.push(
                        json!({"type": "text", "text": "[reasoning only, made by another model]"}),
                    );
                }
                json!({"role": "assistant", "content": kept})
            })
            .collect(),
    )
}

/// The request body. History is sent as is: assistant content goes back
/// unchanged, thinking blocks included, so the history stays append-only.
/// Only a session that switched models gets anything changed (`native`,
/// `history::portable`), and only what this model cannot take.
pub fn body(r: &Request) -> Value {
    let s = r.settings;
    let c = caps(&s.model);
    let messages = crate::history::portable(r.messages, c);
    let messages = native(&messages);
    let mut tools = r.tools.clone();
    if s.web && c.web {
        if let Some(t) = tools.as_array_mut() {
            t.extend(web_tools());
        }
    }
    let mut body = json!({
        "model": s.model,
        "max_tokens": s.max_tokens,
        "system": [{"type": "text", "text": r.system}],
        "tools": tools,
        "messages": messages,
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
    url: String,
    headers: Vec<(&'static str, String)>,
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
            .unwrap_or_else(|_| "https://api.anthropic.com".into());
        Ok(Self {
            agent: http::agent(),
            url: format!("{}/v1/messages", base.trim_end_matches('/')),
            headers: vec![
                ("x-api-key", key),
                ("anthropic-version", API_VERSION.into()),
                ("anthropic-beta", format!("{FALLBACK_BETA},{CLEAR_AT_BETA}")),
            ],
        })
    }
}

impl Model for Anthropic {
    fn send(&self, req: &Request, stop: &AtomicBool, on: &mut dyn FnMut(Shown)) -> Result<Value> {
        let post = http::Post {
            agent: &self.agent,
            url: &self.url,
            headers: &self.headers,
            body: &body(req),
            what: "the Messages API",
        };
        http::stream(&post, stop, on, &|| Box::new(Events::default()))
    }
}

/// The Messages API's events, each a JSON object.
#[derive(Default)]
struct Events(Accumulator);

impl http::Assembler for Events {
    fn feed(&mut self, data: &str) -> Result<Option<Shown>> {
        let ev: Value = serde_json::from_str(data)
            .map_err(|e| anyhow!("an event from the API is not JSON: {e}"))?;
        self.0.feed(&ev)
    }
    fn finish(self: Box<Self>) -> Result<Value> {
        self.0.finish()
    }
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
    fn another_providers_reasoning_and_unparsed_arguments_are_left_out_or_wrapped() {
        let own = vec![
            json!({"role": "user", "content": "hi"}),
            json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "", "signature": "s"},
                {"type": "text", "text": "Hello."}]}),
        ];
        assert!(matches!(native(&own), Cow::Borrowed(_)));
        let foreign = vec![
            json!({"role": "user", "content": "hi"}),
            json!({"role": "assistant", "content": [
                {"type": "reasoning", "text": "hmm"},
                {"type": "tool_use", "id": "c1", "name": "bash", "input": "{oops"}]}),
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "c1", "content": "bad"}]}),
            json!({"role": "assistant", "content": [{"type": "reasoning", "summary": [], "encrypted_content": "x"}]}),
        ];
        let n = native(&foreign);
        assert_eq!(
            n[1]["content"],
            json!([{"type": "tool_use", "id": "c1", "name": "bash",
                "input": {"unparsed_arguments": "{oops"}}])
        );
        assert_eq!(n[2], foreign[2]);
        assert_eq!(n[3]["content"][0]["type"], "text");
    }
}
