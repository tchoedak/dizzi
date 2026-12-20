//! The OpenAI provider: the Responses API (`/responses`), stateless. Every
//! request carries the whole conversation with `store: false`, so nothing
//! lives on OpenAI's side and resume works from the transcript alone, as it
//! does for the other providers. The conversation is kept in the Messages
//! API's shape; this module translates it to Responses input items on the
//! way out and the streamed answer back (pure), and sends it over `http`.
//!
//! Reasoning comes back as an encrypted `reasoning` item, kept in the
//! history as it came (a block of type `reasoning` carrying
//! `encrypted_content`) and sent back with the turn that made it, so the
//! model keeps its chain of thought across tool calls. Reasoning without
//! `encrypted_content` (a Chat host's, kept as text) is never sent.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Map, Value};

use crate::api::{Caps, Effort, Model, Request};
use crate::chat::{arguments, result_text, REASONING};
use crate::http;
use crate::providers::HostConfig;
use crate::sse::{Shown, StreamError};

/// No provider-run tools yet, and the workspace header goes at the end of
/// the user message.
pub const CAPS: Caps = Caps {
    web: false,
    turn_scoped_system: false,
};

/// A kept reasoning item as an input item. The `id` names an item stored on
/// OpenAI's side, which `store: false` never makes, so sending it fails.
fn reasoning_input(block: &Value) -> Option<Value> {
    block.get("encrypted_content")?;
    let mut item = block.as_object()?.clone();
    item.remove("id");
    item.remove("status");
    item.entry("summary").or_insert(json!([]));
    Some(Value::Object(item))
}

/// The conversation as Responses input items. A user message's tool
/// results become `function_call_output` items, which must follow the calls
/// they answer; its text follows as one user message.
pub fn input(history: &[Value]) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for m in history {
        match (m["role"].as_str(), &m["content"]) {
            (Some("user"), Value::String(s)) => out.push(json!({"role": "user", "content": s})),
            (Some("user"), Value::Array(blocks)) => {
                let mut texts = Vec::new();
                for b in blocks {
                    match b["type"].as_str() {
                        Some("tool_result") => {
                            let mut text = result_text(&b["content"])?;
                            if b["is_error"] == true {
                                text = format!("Error: {text}");
                            }
                            out.push(json!({"type": "function_call_output",
                                "call_id": b["tool_use_id"], "output": text}));
                        }
                        Some("text") => texts.push(json!({"type": "input_text", "text": b["text"]})),
                        other => bail!("a user message holds a {other:?} block, which the Responses API cannot carry"),
                    }
                }
                if !texts.is_empty() {
                    out.push(json!({"role": "user", "content": texts}));
                }
            }
            (Some("assistant"), Value::Array(blocks)) => {
                // Consecutive text blocks are one assistant message.
                let mut text: Vec<Value> = Vec::new();
                let flush = |text: &mut Vec<Value>, out: &mut Vec<Value>| {
                    if !text.is_empty() {
                        out.push(json!({"type": "message", "role": "assistant",
                            "content": std::mem::take(text)}));
                    }
                };
                for b in blocks {
                    match b["type"].as_str() {
                        Some("text") => text.push(json!({"type": "output_text", "text": b["text"]})),
                        Some("tool_use") => {
                            flush(&mut text, &mut out);
                            out.push(json!({"type": "function_call", "call_id": b["id"],
                                "name": b["name"], "arguments": arguments(&b["input"])}));
                        }
                        Some(REASONING) => {
                            flush(&mut text, &mut out);
                            out.extend(reasoning_input(b));
                        }
                        // Another provider's thinking means nothing here.
                        Some("thinking") | Some("redacted_thinking") => {}
                        other => bail!("an assistant message holds a {other:?} block, which the Responses API cannot carry"),
                    }
                }
                flush(&mut text, &mut out);
            }
            (Some("system"), Value::String(s)) => out.push(json!({"role": "system", "content": s})),
            (role, _) => bail!("a {role:?} message the Responses API cannot carry"),
        }
    }
    Ok(out)
}

/// dizzi's tools as Responses functions (flat, unlike Chat's).
fn functions(tools: &Value) -> Vec<Value> {
    tools
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| {
            let mut f = json!({"type": "function", "name": t["name"],
                "description": t["description"], "parameters": t["input_schema"]});
            if let Some(s) = t.get("strict") {
                f["strict"] = s.clone();
            }
            f
        })
        .collect()
}

/// The request body. `effort` is `reasoning.effort`, if sent; without it
/// the model is treated as one that does not reason.
pub fn body(r: &Request, effort: Option<&str>) -> Result<Value> {
    let mut b = json!({
        "model": r.settings.model,
        "instructions": r.system,
        "input": input(&crate::history::portable(r.messages, CAPS))?,
        "max_output_tokens": r.settings.max_tokens,
        "stream": true,
        "store": false,
    });
    let tools = functions(r.tools);
    if !tools.is_empty() {
        b["tools"] = Value::Array(tools);
    }
    if let Some(e) = effort {
        b["reasoning"] = json!({"effort": e});
        b["include"] = json!(["reasoning.encrypted_content"]);
    }
    Ok(b)
}

/// The body on a ChatGPT plan, whose route refuses `max_output_tokens`
/// (docs/subscriptions.md); a long answer ends at the model's own limit.
pub fn plan_body(r: &Request, effort: Option<&str>) -> Result<Value> {
    let mut b = body(r, effort)?;
    if let Some(o) = b.as_object_mut() {
        o.remove("max_output_tokens");
    }
    Ok(b)
}

/// What a ChatGPT plan error code means, and whether sending again could
/// help. `None` for a code that is not the plan's.
pub fn plan_error(code: &str, param: Option<&str>) -> Option<(String, bool)> {
    let usage = crate::chatgpt::USAGE_URL;
    Some(match code {
        "subscription_sharing_usage_limit_exceeded" => (
            format!("the ChatGPT plan's usage limit is reached (for the plan, or for dizzi); see {usage}"),
            false,
        ),
        "subscription_sharing_user_not_eligible" => (
            "this ChatGPT account or workspace cannot use its plan in dizzi".into(),
            false,
        ),
        "subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable" => (
            "ChatGPT could not check the plan's usage just now".into(),
            true,
        ),
        "subscription_sharing_unsupported_capability" => (
            format!(
                "the ChatGPT plan does not support part of this request ({})",
                param.unwrap_or("no field named")
            ),
            false,
        ),
        "subscription_sharing_route_not_supported" => {
            ("the ChatGPT plan does not serve this endpoint".into(), false)
        }
        "subscription_sharing_invalid_user" => (
            "ChatGPT did not accept the sign-in: run `dizzi providers` and choose ChatGPT plan to sign in again".into(),
            false,
        ),
        c if c.starts_with("chatpass_v2_") => (
            format!("ChatGPT did not authorize this request ({c}): sign in again in `dizzi providers`"),
            false,
        ),
        _ => return None,
    })
}

/// An HTTP error on the plan route, read the way OpenAI documents it:
/// the plan's codes, or an admission `detail` before any response.
pub fn plan_refusal(status: u16, body: &str) -> Option<http::Refusal> {
    let v: Value = serde_json::from_str(body).ok()?;
    if let Some(code) = v["error"]["code"].as_str() {
        let (message, retry) = plan_error(code, v["error"]["param"].as_str())?;
        return Some(http::Refusal { message, retry });
    }
    // A `detail` names why; whether to send again is the status's, as for
    // any other answer, so a busy or failing route is still retried.
    let detail = v["detail"].as_str()?;
    Some(http::Refusal {
        message: format!("ChatGPT did not admit the request: {detail}"),
        retry: http::retryable_status(status),
    })
}

/// The `reasoning.effort` for `e`: the API has low through xhigh.
pub fn effort(e: Effort) -> Result<&'static str> {
    match e {
        Effort::Max => bail!("the Responses API has no effort above xhigh, so max cannot be sent"),
        e => Ok(e.as_str()),
    }
}

/// Builds one answer from Responses events, in the Messages API's shape.
#[derive(Default)]
pub struct Events {
    /// Finished output items by their index.
    items: BTreeMap<u64, Value>,
    /// The final `response`, from `response.completed` or `.incomplete`.
    response: Option<Value>,
}

impl http::Assembler for Events {
    fn feed(&mut self, data: &str) -> Result<Option<Shown>> {
        let e: Value = serde_json::from_str(data)
            .map_err(|err| anyhow!("an event from the API is not JSON: {err}"))?;
        Ok(match e["type"].as_str().unwrap_or_default() {
            "response.output_item.added" => match e["item"]["type"].as_str() {
                Some(REASONING) => Some(Shown::Thinking),
                Some("function_call") => Some(Shown::Tool(
                    e["item"]["name"].as_str().unwrap_or("?").into(),
                )),
                _ => None,
            },
            "response.output_text.delta" => e["delta"]
                .as_str()
                .filter(|d| !d.is_empty())
                .map(|d| Shown::Text(d.to_string())),
            "response.output_item.done" => {
                let i = e["output_index"]
                    .as_u64()
                    .unwrap_or(self.items.len() as u64);
                self.items.insert(i, e["item"].clone());
                None
            }
            "response.completed" | "response.incomplete" => {
                self.response = Some(e["response"].clone());
                None
            }
            "response.failed" => return Err(failure(&e["response"]["error"], &e)),
            "error" => return Err(failure(&e, &e)),
            _ => None,
        })
    }

    fn finish(self: Box<Self>) -> Result<Value> {
        let Some(r) = self.response else {
            return Err(StreamError {
                message: "the stream ended before the response completed".into(),
                retryable: true,
            }
            .into());
        };
        let items: Vec<Value> = if self.items.is_empty() {
            r["output"].as_array().cloned().unwrap_or_default()
        } else {
            self.items.into_values().collect()
        };
        let incomplete = r["status"] == "incomplete";
        let mut content = Vec::new();
        let mut refused = false;
        for item in items {
            match item["type"].as_str() {
                Some(REASONING) => content.push(item),
                Some("message") => {
                    for part in item["content"].as_array().into_iter().flatten() {
                        match part["type"].as_str() {
                            Some("output_text") => {
                                content.push(json!({"type": "text", "text": part["text"]}))
                            }
                            Some("refusal") => {
                                refused = true;
                                content.push(json!({"type": "text", "text": part["refusal"]}));
                            }
                            other => bail!("a message part of type {other:?} dizzi cannot keep"),
                        }
                    }
                }
                Some("function_call") => {
                    let name = item["name"].as_str().unwrap_or_default();
                    if name.is_empty() {
                        bail!("a function call has no name");
                    }
                    // As in chat.rs: arguments that are not JSON stay the
                    // string the model wrote, unless cut off at the limit.
                    let raw = item["arguments"].as_str().unwrap_or_default();
                    let input = match raw.trim() {
                        "" => json!({}),
                        a => serde_json::from_str::<Value>(a).unwrap_or_else(|_| {
                            if incomplete {
                                json!({})
                            } else {
                                json!(raw)
                            }
                        }),
                    };
                    content.push(json!({"type": "tool_use", "id": item["call_id"],
                        "name": name, "input": input}));
                }
                other => bail!("an output item of type {other:?} dizzi cannot keep"),
            }
        }
        let has_calls = content.iter().any(|b| b["type"] == "tool_use");
        let stop = match (
            r["status"].as_str(),
            r["incomplete_details"]["reason"].as_str(),
        ) {
            (Some("completed"), _) if refused => "refusal",
            (Some("completed"), _) if has_calls => "tool_use",
            (Some("completed"), _) => "end_turn",
            (Some("incomplete"), Some("max_output_tokens")) => "max_tokens",
            (Some("incomplete"), Some("content_filter")) => "refusal",
            (status, reason) => bail!("the response ended {status:?} ({reason:?})"),
        };
        let u = &r["usage"];
        let n = |v: &Value| v.as_u64().unwrap_or(0);
        let cached = n(&u["input_tokens_details"]["cached_tokens"]);
        let mut usage = Map::new();
        usage.insert(
            "input_tokens".into(),
            json!(n(&u["input_tokens"]).saturating_sub(cached)),
        );
        usage.insert("output_tokens".into(), json!(n(&u["output_tokens"])));
        usage.insert("cache_read_input_tokens".into(), json!(cached));
        usage.insert("cache_creation_input_tokens".into(), json!(0));
        if !u.is_object() {
            usage.insert("unreported".into(), json!(true));
        }
        Ok(json!({
            "id": r["id"],
            "type": "message",
            "role": "assistant",
            "model": r["model"],
            "content": content,
            "stop_reason": stop,
            "usage": usage,
        }))
    }
}

/// A failure the API reported mid-stream, from its error object `err`
/// (documented flat, sometimes nested under `error`) within `event`. Its
/// server errors are retried; spent usage is `Exhausted`, which the agent
/// fails over on. A failure that names neither code nor message quotes the
/// event, so the reason is never lost.
fn failure(err: &Value, event: &Value) -> anyhow::Error {
    let field = |k: &str| err[k].as_str().or_else(|| err["error"][k].as_str());
    let (code, message) = (field("code"), field("message"));
    if code.is_none() && message.is_none() {
        let raw = event.to_string();
        let cut = raw.char_indices().nth(600).map_or(raw.len(), |(i, _)| i);
        return StreamError {
            message: format!(
                "the API failed the response without a code or message: {}",
                &raw[..cut]
            ),
            retryable: false,
        }
        .into();
    }
    failure_of(code, message)
}

fn failure_of(code: Option<&str>, message: Option<&str>) -> anyhow::Error {
    if code.is_some_and(crate::failover::exhausted_code) {
        let why = code
            .and_then(|c| plan_error(c, None))
            .map(|(m, _)| m)
            .unwrap_or_else(|| message.unwrap_or("no message").to_string());
        return crate::failover::Exhausted {
            what: "the Responses API".into(),
            why,
        }
        .into();
    }
    if let Some((m, retryable)) = code.and_then(|c| plan_error(c, None)) {
        return StreamError {
            message: m,
            retryable,
        }
        .into();
    }
    StreamError {
        message: format!(
            "the API failed the response ({}): {}",
            code.unwrap_or("no code"),
            message.unwrap_or("no message")
        ),
        retryable: code == Some("server_error"),
    }
    .into()
}

/// OpenAI's Responses API, or a host serving the same API.
pub struct Responses {
    agent: ureq::Agent,
    url: String,
    headers: Vec<(&'static str, String)>,
    config: HostConfig,
    /// On a ChatGPT plan: where each request's access token comes from.
    plan: Option<Box<dyn Fn() -> Result<String> + Send + Sync>>,
}

impl Responses {
    pub fn new(config: HostConfig) -> Self {
        let mut headers = Vec::new();
        if let Some(k) = &config.key {
            headers.push(("authorization", format!("Bearer {k}")));
        }
        Self {
            agent: http::agent(),
            url: format!("{}/responses", config.base_url.trim_end_matches('/')),
            headers,
            config,
            plan: None,
        }
    }

    /// OpenAI on the human's ChatGPT plan: `token` gives each request its
    /// access token (refreshed as needed), and there is no API key.
    pub fn plan(token: Box<dyn Fn() -> Result<String> + Send + Sync>) -> Self {
        let mut r = Self::new(HostConfig {
            base_url: crate::chatgpt::RESOURCE.into(),
            key: None,
            reasoning_effort: true,
            effort_above_high: false,
            free: false,
            prices: BTreeMap::new(),
        });
        r.plan = Some(token);
        r
    }
}

impl Model for Responses {
    fn send(&self, req: &Request, stop: &AtomicBool, on: &mut dyn FnMut(Shown)) -> Result<Value> {
        let effort = self.effort(req.settings.effort)?;
        let mut headers = self.headers.clone();
        let body = match &self.plan {
            Some(token) => {
                headers.push(("authorization", format!("Bearer {}", token()?)));
                plan_body(req, effort)?
            }
            None => body(req, effort)?,
        };
        let post = http::Post {
            agent: &self.agent,
            url: &self.url,
            headers: &headers,
            body: &body,
            what: if self.plan.is_some() {
                "the ChatGPT plan"
            } else {
                "the Responses API"
            },
            explain: self
                .plan
                .as_ref()
                .map(|_| plan_refusal as fn(u16, &str) -> _),
        };
        http::stream(&post, stop, on, &|| Box::new(Events::default()))
    }

    fn effort(&self, e: Effort) -> Result<Option<&'static str>> {
        if self.config.reasoning_effort {
            effort(e).map(Some)
        } else {
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{Provider, Settings};
    use crate::http::Assembler;

    fn assemble(events: &[Value]) -> (Result<Value>, Vec<Shown>) {
        let mut a = Box::new(Events::default());
        let mut shown = Vec::new();
        for e in events {
            if let Some(s) = a.feed(&e.to_string()).unwrap() {
                shown.push(s);
            }
        }
        (a.finish(), shown)
    }

    fn done(i: u64, item: Value) -> Value {
        json!({"type": "response.output_item.done", "output_index": i, "item": item})
    }

    fn end(status: &str, reason: Option<&str>, usage: Value) -> Value {
        json!({"type": format!("response.{}", if status == "completed" { "completed" } else { "incomplete" }),
            "response": {"id": "resp_1", "model": "gpt-x", "status": status, "output": [],
                "incomplete_details": reason.map(|r| json!({"reason": r})), "usage": usage}})
    }

    #[test]
    fn a_streamed_tool_call_becomes_a_messages_answer() {
        // The shape OpenAI and Ollama 0.40 send, reasoning first.
        let rs = json!({"type": "reasoning", "id": "rs_1", "summary": [{"type": "summary_text", "text": "Run it."}],
            "encrypted_content": "gAAA"});
        let (m, shown) = assemble(&[
            json!({"type": "response.created", "response": {"status": "in_progress"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                "item": {"type": "reasoning", "id": "rs_1", "summary": []}}),
            json!({"type": "response.reasoning_summary_text.delta", "delta": "Run"}),
            done(0, rs.clone()),
            json!({"type": "response.output_item.added", "output_index": 1,
                "item": {"type": "message", "role": "assistant", "content": []}}),
            json!({"type": "response.output_text.delta", "output_index": 1, "delta": "Running."}),
            done(
                1,
                json!({"type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": "Running.", "annotations": []}]}),
            ),
            json!({"type": "response.output_item.added", "output_index": 2,
                "item": {"type": "function_call", "name": "bash", "call_id": "call_a", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "delta": "{\"command\""}),
            done(
                2,
                json!({"type": "function_call", "id": "fc_1", "call_id": "call_a", "name": "bash",
                "arguments": "{\"command\":\"echo hi\"}", "status": "completed"}),
            ),
            end(
                "completed",
                None,
                json!({"input_tokens": 140, "input_tokens_details": {"cached_tokens": 128},
                "output_tokens": 30, "output_tokens_details": {"reasoning_tokens": 20}}),
            ),
        ]);
        let m = m.unwrap();
        assert_eq!(
            shown,
            [
                Shown::Thinking,
                Shown::Text("Running.".into()),
                Shown::Tool("bash".into())
            ]
        );
        assert_eq!(
            (&m["stop_reason"], &m["model"]),
            (&json!("tool_use"), &json!("gpt-x"))
        );
        assert_eq!(
            m["content"],
            json!([
                rs,
                {"type": "text", "text": "Running."},
                {"type": "tool_use", "id": "call_a", "name": "bash", "input": {"command": "echo hi"}},
            ])
        );
        let u = &m["usage"];
        assert_eq!(
            (
                &u["input_tokens"],
                &u["cache_read_input_tokens"],
                &u["output_tokens"]
            ),
            (&json!(12), &json!(128), &json!(30))
        );
        assert!(u.get("unreported").is_none());
    }

    #[test]
    fn endings_map_and_odd_answers_say_so() {
        let call = |args: &str| {
            done(
                0,
                json!({"type": "function_call", "call_id": "c", "name": "bash", "arguments": args}),
            )
        };
        let text = done(
            0,
            json!({"type": "message", "content": [{"type": "output_text", "text": "x"}]}),
        );
        let usage = json!({"input_tokens": 1, "output_tokens": 1});
        let stop = |events: &[Value]| assemble(events).0.unwrap()["stop_reason"].clone();
        assert_eq!(
            stop(&[text.clone(), end("completed", None, usage.clone())]),
            "end_turn"
        );
        // Bad JSON stays as written, so the tool refuses it and says why.
        let m = assemble(&[call("{oops"), end("completed", None, usage.clone())])
            .0
            .unwrap();
        assert_eq!(
            (&m["stop_reason"], &m["content"][0]["input"]),
            (&json!("tool_use"), &json!("{oops"))
        );
        // Cut off at the limit: never run, so no input.
        let m = assemble(&[
            call("{\"comm"),
            end("incomplete", Some("max_output_tokens"), usage.clone()),
        ])
        .0
        .unwrap();
        assert_eq!(
            (&m["stop_reason"], &m["content"][0]["input"]),
            (&json!("max_tokens"), &json!({}))
        );
        assert_eq!(
            stop(&[end("incomplete", Some("content_filter"), usage.clone())]),
            "refusal"
        );
        let refusal = done(
            0,
            json!({"type": "message", "content": [{"type": "refusal", "refusal": "No."}]}),
        );
        let m = assemble(&[refusal, end("completed", None, usage.clone())])
            .0
            .unwrap();
        assert_eq!(
            (&m["stop_reason"], &m["content"][0]["text"]),
            (&json!("refusal"), &json!("No."))
        );
        assert!(assemble(&[end("incomplete", Some("weird"), usage.clone())])
            .0
            .is_err());
        let web = done(0, json!({"type": "web_search_call"}));
        assert!(assemble(&[web, end("completed", None, usage)]).0.is_err());
        // Items only in the final response are kept too.
        let mut only_final = end("completed", None, json!({}));
        only_final["response"]["output"] =
            json!([{"type": "message", "content": [{"type": "output_text", "text": "hi"}]}]);
        assert_eq!(
            assemble(&[only_final]).0.unwrap()["content"][0]["text"],
            "hi"
        );
        // No usage: recorded as unreported, not as zero.
        let m = assemble(&[text, end("completed", None, Value::Null)])
            .0
            .unwrap();
        assert_eq!(m["usage"]["unreported"], true);
        // A stream that stops before the response completes is retried, as
        // is a server error; other failures are not.
        let err = assemble(&[]).0.unwrap_err();
        assert!(err.downcast_ref::<StreamError>().unwrap().retryable);
        let fail = |code: &str| {
            Events::default()
                .feed(&json!({"type": "response.failed", "response": {"error": {"code": code, "message": "m"}}}).to_string())
                .unwrap_err()
                .downcast::<StreamError>()
                .unwrap()
        };
        assert!(fail("server_error").retryable);
        assert!(!fail("invalid_prompt").retryable);
        let spent = Events::default()
            .feed(r#"{"type": "error", "code": "insufficient_quota", "message": "quota"}"#)
            .unwrap_err();
        assert!(spent.is::<crate::failover::Exhausted>(), "{spent:#}");
        let e = Events::default()
            .feed(r#"{"type": "error", "code": "rate_limit_exceeded", "message": "slow down"}"#)
            .unwrap_err();
        assert!(format!("{e:#}").contains("slow down"), "{e:#}");
        // Failure events in shapes other than the documented one keep
        // what they say, so the human sees why the response failed.
        let nested = Events::default()
            .feed(r#"{"type": "error", "error": {"code": "server_error", "message": "upstream"}}"#)
            .unwrap_err()
            .downcast::<StreamError>()
            .unwrap();
        assert!(
            nested.message.contains("upstream") && nested.retryable,
            "{}",
            nested.message
        );
        let bare = Events::default()
            .feed(r#"{"type": "response.failed", "response": {"status": "failed", "error": null, "detail": "odd"}}"#)
            .unwrap_err();
        assert!(
            format!("{bare:#}").contains("\"detail\":\"odd\""),
            "{bare:#}"
        );
    }

    #[test]
    fn the_conversation_translates_to_input_items() {
        let history = vec![
            json!({"role": "user", "content": "fix it"}),
            json!({"role": "assistant", "content": [
                {"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "gAAA"},
                {"type": "reasoning", "text": "a Chat host's, not sent"},
                {"type": "thinking", "thinking": "", "signature": "s"},
                {"type": "text", "text": "Looking."},
                {"type": "text", "text": "Twice."},
                {"type": "tool_use", "id": "c1", "name": "bash", "input": {"command": "ls"}},
                {"type": "tool_use", "id": "c2", "name": "bash", "input": "{oops"},
            ]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "c1", "content": "a.py"},
                {"type": "tool_result", "tool_use_id": "c2", "content": [{"type": "text", "text": "bad input"}], "is_error": true},
                {"type": "text", "text": "dizzi memory: a note"},
                {"type": "text", "text": "<header>"},
            ]}),
        ];
        assert_eq!(
            input(&history).unwrap(),
            vec![
                json!({"role": "user", "content": "fix it"}),
                json!({"type": "reasoning", "summary": [], "encrypted_content": "gAAA"}),
                json!({"type": "message", "role": "assistant", "content": [
                    {"type": "output_text", "text": "Looking."}, {"type": "output_text", "text": "Twice."}]}),
                json!({"type": "function_call", "call_id": "c1", "name": "bash", "arguments": "{\"command\":\"ls\"}"}),
                json!({"type": "function_call", "call_id": "c2", "name": "bash", "arguments": "{oops"}),
                json!({"type": "function_call_output", "call_id": "c1", "output": "a.py"}),
                json!({"type": "function_call_output", "call_id": "c2", "output": "Error: bad input"}),
                json!({"role": "user", "content": [
                    {"type": "input_text", "text": "dizzi memory: a note"},
                    {"type": "input_text", "text": "<header>"}]}),
            ]
        );
        let web = vec![json!({"role": "assistant", "content": [{"type": "server_tool_use"}]})];
        assert!(input(&web).is_err());
    }

    #[test]
    fn the_plan_body_drops_what_the_plan_route_refuses() {
        let s = Settings {
            provider: Provider::ChatGPT,
            model: "gpt-x".into(),
            ..Settings::default()
        };
        let tools = crate::tools::definitions();
        let msgs = vec![json!({"role": "user", "content": "hi"})];
        let r = Request {
            settings: &s,
            system: "sys",
            tools: &tools,
            messages: &msgs,
        };
        let b = plan_body(&r, Some("high")).unwrap();
        assert!(b.get("max_output_tokens").is_none(), "{b}");
        assert_eq!((&b["store"], &b["stream"]), (&json!(false), &json!(true)));
        assert_eq!(
            b["instructions"], "sys",
            "instructions, never a system item"
        );
        assert_eq!(b["reasoning"]["effort"], "high");
        assert_eq!(b["tools"], body(&r, Some("high")).unwrap()["tools"]);
    }

    #[test]
    fn plan_errors_say_what_to_do_and_a_spent_limit_is_not_retried() {
        let limit = json!({"error": {"code": "subscription_sharing_usage_limit_exceeded",
            "message": "x"}})
        .to_string();
        let r = plan_refusal(429, &limit).unwrap();
        assert!(
            !r.retry && r.message.contains("chatgpt.com/settings/usage"),
            "{r:?}"
        );
        let busy = json!({"error": {"code": "subscription_sharing_usage_unavailable"}}).to_string();
        assert!(plan_refusal(503, &busy).unwrap().retry);
        let field = json!({"error": {"code": "subscription_sharing_unsupported_capability",
            "param": "tools[0]"}})
        .to_string();
        let r = plan_refusal(400, &field).unwrap();
        assert!(!r.retry && r.message.contains("tools[0]"), "{r:?}");
        let r = plan_refusal(403, r#"{"detail": "region"}"#).unwrap();
        assert!(!r.retry && r.message.contains("region"));
        assert!(plan_refusal(503, r#"{"detail": "down"}"#).unwrap().retry);
        // A `detail` on a status the usual rule retries is retried too.
        for status in [408, 429, 500, 502] {
            let r = plan_refusal(status, r#"{"detail": "temporarily unavailable"}"#).unwrap();
            assert!(r.retry, "{status}: {r:?}");
        }
        assert!(!plan_refusal(400, r#"{"detail": "bad"}"#).unwrap().retry);
        // Anything else keeps the usual rule.
        assert_eq!(
            plan_refusal(429, r#"{"error": {"code": "rate_limit_exceeded"}}"#),
            None
        );
        assert_eq!(plan_refusal(500, "not json"), None);
        // Mid-stream, the same codes read the same way; the spent limit is
        // `Exhausted`, which is never retried and fails over.
        let e = failure_of(Some("subscription_sharing_usage_limit_exceeded"), None);
        let e = e.downcast_ref::<crate::failover::Exhausted>().unwrap();
        assert!(e.why.contains("usage limit"), "{e}");
    }

    /// A server that answers every request with `status` and `body` and
    /// counts the requests, keeping each one's head.
    fn serve(status: u16, body: String) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut head, mut len) = (String::new(), 0);
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    if line.trim().is_empty() {
                        break;
                    }
                    head.push_str(&line);
                }
                let mut buf = vec![0; len];
                reader.read_exact(&mut buf).unwrap();
                tx.send(head).unwrap();
                write!(stream, "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        (url, rx)
    }

    #[test]
    fn a_plan_request_carries_the_fresh_token_and_stops_at_a_spent_limit() {
        let limit = json!({"error": {"code": "subscription_sharing_usage_limit_exceeded"}});
        let (url, seen) = serve(429, limit.to_string());
        let token = format!("t-{}", 7);
        let t = token.clone();
        let mut m = Responses::plan(Box::new(move || Ok(t.clone())));
        m.url = format!("{url}/responses");
        let s = Settings {
            provider: Provider::ChatGPT,
            model: "gpt-x".into(),
            ..Settings::default()
        };
        let tools = json!([]);
        let msgs = vec![json!({"role": "user", "content": "hi"})];
        let r = Request {
            settings: &s,
            system: "sys",
            tools: &tools,
            messages: &msgs,
        };
        let stop = AtomicBool::new(false);
        let e = m.send(&r, &stop, &mut |_| {}).unwrap_err();
        // A spent limit is `Exhausted`, so the session fails over on it,
        // in the plan's own words.
        assert!(e.is::<crate::failover::Exhausted>(), "{e:#}");
        let e = e.to_string();
        assert!(
            e.contains("the ChatGPT plan says the usage is spent") && e.contains("usage limit"),
            "{e}"
        );
        let head = seen.recv().unwrap().to_lowercase();
        assert!(
            head.contains(&format!("authorization: bearer {token}")),
            "{head}"
        );
        assert!(
            seen.try_recv().is_err(),
            "a spent limit is sent once, not retried"
        );
        // A sign-in that fails sends nothing.
        let none = Responses::plan(Box::new(|| anyhow::bail!("not signed in to ChatGPT")));
        assert!(none
            .send(&r, &stop, &mut |_| {})
            .unwrap_err()
            .to_string()
            .contains("not signed in"));
    }

    #[test]
    fn the_body_is_stateless_and_carries_effort_only_when_asked() {
        let s = Settings {
            provider: Provider::OpenAI,
            model: "gpt-x".into(),
            ..Settings::default()
        };
        let tools = crate::tools::definitions();
        let msgs = vec![json!({"role": "user", "content": "hi"})];
        let r = Request {
            settings: &s,
            system: "sys",
            tools: &tools,
            messages: &msgs,
        };
        let b = body(&r, Some("high")).unwrap();
        assert_eq!(
            (&b["model"], &b["instructions"]),
            (&json!("gpt-x"), &json!("sys"))
        );
        assert_eq!(
            (&b["store"], &b["max_output_tokens"]),
            (&json!(false), &json!(64_000))
        );
        assert_eq!(b["reasoning"]["effort"], "high");
        assert_eq!(b["include"], json!(["reasoning.encrypted_content"]));
        let f = &b["tools"][0];
        assert_eq!(
            (&f["type"], &f["name"], &f["strict"]),
            (&json!("function"), &json!("read_file"), &json!(true))
        );
        assert_eq!(f["parameters"]["type"], "object");
        let plain = body(&r, None).unwrap();
        assert!(plain.get("reasoning").is_none() && plain.get("include").is_none());
        assert_eq!(effort(Effort::Xhigh).unwrap(), "xhigh");
        assert!(effort(Effort::Max).is_err());
    }
}
