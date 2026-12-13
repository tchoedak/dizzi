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
use crate::interrupt::Interrupted;
use crate::sse::{Accumulator, Shown};

pub const API_VERSION: &str = "2026-10-21";
/// Refusal fallbacks: on a policy decline the API reruns the request on a
/// fallback model it picks by category.
pub const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
/// Fallback credit: a refusal's `stop_details` carry a token that lets a
/// retry on another model bill the cached history at cache-read rates.
pub const FALLBACK_CREDIT_BETA: &str = "fallback-credit-2026-07-01";
/// Where a refused request goes when the server's own fallback did not
/// serve it and named no model: what `fallbacks: "default"` routes cyber
/// refusals to.
pub const FALLBACK_MODEL: &str = "claude-opus-4-8";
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
    /// `ANTHROPIC_API_KEY`, else the key `dizzi providers` saved in
    /// `home/anthropic-key`; and `ANTHROPIC_BASE_URL` if set.
    pub fn load(home: &std::path::Path) -> Result<Self> {
        let key = match env_key() {
            Some(k) => k,
            None => crate::providers::read_key(home, crate::setup::ANTHROPIC)?.ok_or_else(|| {
                anyhow!(
                    "no Anthropic API key: set ANTHROPIC_API_KEY, or run `dizzi providers` to save one to {}",
                    crate::providers::key_path(home, crate::setup::ANTHROPIC).display()
                )
            })?,
        };
        Ok(Self {
            agent: http::agent(),
            url: format!("{}/v1/messages", base_url()),
            headers: vec![
                ("x-api-key", key),
                ("anthropic-version", API_VERSION.into()),
                (
                    "anthropic-beta",
                    format!("{FALLBACK_BETA},{FALLBACK_CREDIT_BETA},{CLEAR_AT_BETA}"),
                ),
            ],
        })
    }
}

/// `ANTHROPIC_API_KEY`, where it is set and not empty.
pub fn env_key() -> Option<String> {
    std::env::var("ANTHROPIC_API_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty())
}

/// The API's root: `ANTHROPIC_BASE_URL`, else Anthropic's.
pub fn base_url() -> String {
    std::env::var("ANTHROPIC_BASE_URL")
        .ok()
        .filter(|u| !u.trim().is_empty())
        .unwrap_or_else(|| crate::setup::ANTHROPIC_URL.into())
        .trim_end_matches('/')
        .to_string()
}

/// The request to send again after `refused`, client-side, when the
/// server's fallback did not serve it: the same request on the recommended
/// model (else `FALLBACK_MODEL`), with the fallback credit if one came.
/// The server declines to fall back again in some conversations that
/// already fell back once; Claude Code recovers those, so dizzi does too.
/// `None` when the response was not a refusal, the request asked for no
/// fallbacks, or the refusal already came from the fallback model.
pub fn retry_body(sent: &Value, refused: &Value) -> Option<Value> {
    if refused["stop_reason"] != "refusal" || sent.get("fallbacks").is_none() {
        return None;
    }
    let details = &refused["stop_details"];
    let to = details["recommended_model"]
        .as_str()
        .unwrap_or(FALLBACK_MODEL);
    if refused["model"] == to || sent["model"] == to {
        return None;
    }
    let mut retry = sent.clone();
    let fields = retry.as_object_mut()?;
    fields.remove("fallbacks");
    fields.insert("model".into(), json!(to));
    if let Some(token) = details["fallback_credit_token"].as_str() {
        fields.insert("fallback_credit_token".into(), json!(token));
    }
    Some(retry)
}

/// `answer` with the usage of the `refused` attempt before it added, since
/// that attempt was billed. Each attempt stays in `iterations`, the answer's
/// last, so the context is still the answer's.
pub fn with_refused_usage(mut answer: Value, refused: &Value) -> Value {
    let attempts = |m: &Value| -> Vec<Value> {
        match m["usage"]["iterations"].as_array() {
            Some(i) if !i.is_empty() => i.clone(),
            _ => vec![json!({
                "type": "message",
                "model": m["model"],
                "input_tokens": m["usage"]["input_tokens"],
                "output_tokens": m["usage"]["output_tokens"],
                "cache_read_input_tokens": m["usage"]["cache_read_input_tokens"],
                "cache_creation_input_tokens": m["usage"]["cache_creation_input_tokens"],
            })],
        }
    };
    let mut iterations = attempts(refused);
    iterations.extend(attempts(&answer));
    for k in [
        "input_tokens",
        "output_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
    ] {
        let sum =
            answer["usage"][k].as_u64().unwrap_or(0) + refused["usage"][k].as_u64().unwrap_or(0);
        answer["usage"][k] = json!(sum);
    }
    answer["usage"]["iterations"] = Value::Array(iterations);
    answer
}

impl Anthropic {
    fn post(&self, body: &Value, stop: &AtomicBool, on: &mut dyn FnMut(Shown)) -> Result<Value> {
        let post = http::Post {
            agent: &self.agent,
            url: &self.url,
            headers: &self.headers,
            body,
            what: "the Messages API",
            explain: None,
        };
        http::stream(&post, stop, on, &|| Box::new(Events::default()))
    }
}

impl Model for Anthropic {
    fn send(&self, req: &Request, stop: &AtomicBool, on: &mut dyn FnMut(Shown)) -> Result<Value> {
        let sent = body(req);
        let first = self.post(&sent, stop, on)?;
        let Some(mut retry) = retry_body(&sent, &first) else {
            return Ok(first);
        };
        on(Shown::Retry(format!(
            "{} declined ({}); sending it to {}",
            first["model"].as_str().unwrap_or("the model"),
            first["stop_details"]["category"]
                .as_str()
                .unwrap_or("no category"),
            retry["model"].as_str().unwrap_or("?")
        )));
        let answer = match self.post(&retry, stop, on) {
            Ok(a) => a,
            // A credit the server will not honor is dropped, not the retry.
            Err(e) if !e.is::<Interrupted>() && retry.get("fallback_credit_token").is_some() => {
                on(Shown::Retry(format!(
                    "the fallback credit was refused ({e:#}); sending without it"
                )));
                retry
                    .as_object_mut()
                    .map(|f| f.remove("fallback_credit_token"));
                self.post(&retry, stop, on)?
            }
            Err(e) => return Err(e),
        };
        Ok(with_refused_usage(answer, &first))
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

    fn refusal(model: &str, details: Value) -> Value {
        json!({"model": model, "stop_reason": "refusal", "stop_details": details,
            "content": [], "usage": {"input_tokens": 10, "output_tokens": 5,
            "cache_read_input_tokens": 1000, "cache_creation_input_tokens": 20}})
    }

    #[test]
    fn a_refusal_the_server_did_not_fall_back_from_is_sent_to_the_fallback_model() {
        let sent = json!({"model": "claude-opus-5-5", "fallbacks": "default",
            "messages": [{"role": "user", "content": "hi"}], "tools": [], "system": []});
        let token = format!("tok-{}", 1);
        let refused = refusal(
            "claude-opus-5-5",
            json!({"type": "refusal", "category": "cyber",
            "fallback_credit_token": token, "recommended_model": null}),
        );
        let retry = retry_body(&sent, &refused).unwrap();
        assert_eq!(retry["model"], FALLBACK_MODEL);
        assert_eq!(retry["fallback_credit_token"], json!(token));
        assert!(retry.get("fallbacks").is_none());
        // Every prompt-shaping field is the request as sent.
        for k in ["messages", "tools", "system"] {
            assert_eq!(retry[k], sent[k]);
        }
        // A recommended model wins over the default one.
        let named = refusal(
            "claude-opus-5-5",
            json!({"recommended_model": "claude-opus-5"}),
        );
        assert_eq!(retry_body(&sent, &named).unwrap()["model"], "claude-opus-5");
        // No token: none is sent.
        let bare = refusal("claude-opus-5-5", json!({"fallback_credit_token": null}));
        assert!(retry_body(&sent, &bare)
            .unwrap()
            .get("fallback_credit_token")
            .is_none());
    }

    #[test]
    fn some_refusals_are_final() {
        let sent = json!({"model": "claude-opus-5-5", "fallbacks": "default"});
        // The fallback model itself declined: the whole chain refused.
        assert!(retry_body(&sent, &refusal(FALLBACK_MODEL, json!({}))).is_none());
        // No fallbacks were asked for.
        let plain = json!({"model": "claude-opus-5-5"});
        assert!(retry_body(&plain, &refusal("claude-opus-5-5", json!({}))).is_none());
        // Not a refusal.
        let ok = json!({"model": "claude-opus-5-5", "stop_reason": "end_turn"});
        assert!(retry_body(&sent, &ok).is_none());
    }

    #[test]
    fn the_refused_attempt_is_billed_and_the_answer_sets_the_context() {
        let refused = refusal("claude-opus-5-5", json!({}));
        let answer = json!({"model": FALLBACK_MODEL, "stop_reason": "end_turn",
            "usage": {"input_tokens": 3, "output_tokens": 7,
                "cache_read_input_tokens": 900, "cache_creation_input_tokens": 0}});
        let merged = with_refused_usage(answer, &refused);
        let u = crate::api::Usage::of(&merged);
        assert_eq!(
            (u.input, u.output, u.cache_read, u.cache_write),
            (13, 12, 1900, 20)
        );
        assert_eq!(merged["usage"]["iterations"].as_array().unwrap().len(), 2);
        assert_eq!(crate::api::Usage::context_of(&merged), 903);
    }
}
