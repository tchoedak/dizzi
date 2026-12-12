//! A Chat Completions provider: any host with an OpenAI-compatible
//! `/chat/completions` (Ollama, OpenRouter, Together, Groq, vLLM, LM Studio).
//! The conversation is kept in the Messages API's shape; this module
//! translates it to Chat messages on the way out and the streamed answer
//! back on the way in (pure), and sends it over `http` (the edge).
//!
//! Reasoning a model streams is kept in the transcript as a `reasoning`
//! block but never sent back: these hosts do not take it, and models such
//! as Qwen3 are meant to see their earlier turns without it.

use std::sync::atomic::AtomicBool;

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Map, Value};

use crate::api::{Caps, Effort, Model, Request};
use crate::http;
use crate::providers::HostConfig;
use crate::sse::{Shown, StreamError};

/// No provider-run tools, and the workspace header goes at the end of the
/// user message.
pub const CAPS: Caps = Caps {
    web: false,
    turn_scoped_system: false,
};

/// The block type a Chat model's reasoning is kept as.
pub const REASONING: &str = "reasoning";

/// The text of a tool result's content: a string, or text blocks.
pub(crate) fn result_text(content: &Value) -> Result<String> {
    match content {
        Value::String(s) => Ok(s.clone()),
        Value::Array(blocks) => blocks
            .iter()
            .map(|b| match b["type"].as_str() {
                Some("text") => Ok(b["text"].as_str().unwrap_or_default().to_string()),
                other => bail!(
                    "a tool result holds a {other:?} block, which Chat Completions cannot carry"
                ),
            })
            .collect::<Result<Vec<_>>>()
            .map(|t| t.join("\n")),
        Value::Null => Ok(String::new()),
        other => bail!("a tool result's content is {other}"),
    }
}

/// The conversation as Chat messages. A user message's tool results become
/// `tool` messages, which must follow the assistant message that called
/// them; its text follows as one user message.
pub fn messages(system: &str, history: &[Value]) -> Result<Vec<Value>> {
    let mut out = vec![json!({"role": "system", "content": system})];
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
                            out.push(json!({"role": "tool", "tool_call_id": b["tool_use_id"], "content": text}));
                        }
                        Some("text") => texts.push(b["text"].as_str().unwrap_or_default()),
                        other => bail!("a user message holds a {other:?} block, which Chat Completions cannot carry"),
                    }
                }
                if !texts.is_empty() {
                    out.push(json!({"role": "user", "content": texts.join("\n\n")}));
                }
            }
            (Some("assistant"), Value::Array(blocks)) => {
                let mut text = Vec::new();
                let mut calls = Vec::new();
                for b in blocks {
                    match b["type"].as_str() {
                        Some("text") => text.push(b["text"].as_str().unwrap_or_default()),
                        Some("tool_use") => calls.push(json!({
                            "id": b["id"], "type": "function",
                            "function": {"name": b["name"], "arguments": arguments(&b["input"])},
                        })),
                        // Reasoning stays out: see the module note.
                        Some(REASONING) | Some("thinking") | Some("redacted_thinking") => {}
                        other => bail!("an assistant message holds a {other:?} block, which Chat Completions cannot carry"),
                    }
                }
                let mut a = json!({"role": "assistant",
                    "content": if text.is_empty() { Value::Null } else { json!(text.join("\n")) }});
                if !calls.is_empty() {
                    a["tool_calls"] = Value::Array(calls);
                }
                out.push(a);
            }
            (Some("system"), Value::String(s)) => out.push(json!({"role": "system", "content": s})),
            (role, _) => bail!("a {role:?} message Chat Completions cannot carry"),
        }
    }
    Ok(out)
}

/// A call's input as the `arguments` string. Arguments that were not JSON
/// are kept as the string the model wrote (see `Events::finish`), so they go
/// back exactly as they came.
pub(crate) fn arguments(input: &Value) -> String {
    match input {
        Value::String(raw) => raw.clone(),
        v => v.to_string(),
    }
}

/// dizzi's tools as Chat functions.
fn functions(tools: &Value) -> Vec<Value> {
    tools
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| {
            let mut f = json!({"name": t["name"], "description": t["description"],
                "parameters": t["input_schema"]});
            if let Some(s) = t.get("strict") {
                f["strict"] = s.clone();
            }
            json!({"type": "function", "function": f})
        })
        .collect()
}

/// The request body. `effort` is the `reasoning_effort` value, if sent.
pub fn body(r: &Request, effort: Option<&str>) -> Result<Value> {
    let mut b = json!({
        "model": r.settings.model,
        "messages": messages(r.system, &crate::history::portable(r.messages, CAPS))?,
        "max_tokens": r.settings.max_tokens,
        "stream": true,
        "stream_options": {"include_usage": true},
    });
    let tools = functions(r.tools);
    if !tools.is_empty() {
        b["tools"] = Value::Array(tools);
    }
    if let Some(e) = effort {
        b["reasoning_effort"] = json!(e);
    }
    Ok(b)
}

/// The `reasoning_effort` for `e` on a host that takes one: Chat Completions
/// has low, medium and high.
pub fn effort(e: Effort) -> Result<&'static str> {
    match e {
        // OpenAI's Chat Completions names these; hosts behind it forward
        // them or refuse per model (Ollama cloud forwards `max`).
        Effort::Low | Effort::Medium | Effort::High | Effort::Xhigh | Effort::Max => Ok(e.as_str()),
    }
}

#[derive(Default)]
struct Call {
    id: String,
    name: String,
    args: String,
}

/// Builds one answer from Chat Completions chunks, in the Messages API's
/// shape.
#[derive(Default)]
pub struct Events {
    id: Option<Value>,
    model: Option<Value>,
    text: String,
    reasoning: String,
    calls: Vec<Call>,
    finish: Option<String>,
    usage: Option<Value>,
}

impl http::Assembler for Events {
    fn feed(&mut self, data: &str) -> Result<Option<Shown>> {
        if data == "[DONE]" {
            return Ok(None);
        }
        let c: Value = serde_json::from_str(data)
            .map_err(|e| anyhow!("a chunk from the API is not JSON: {e}"))?;
        if !c["error"].is_null() {
            let msg = c["error"]["message"]
                .as_str()
                .or(c["error"].as_str())
                .unwrap_or("an error");
            return Err(StreamError {
                message: format!("the API sent an error mid-stream: {msg}"),
                retryable: false,
            }
            .into());
        }
        self.id.get_or_insert_with(|| c["id"].clone());
        self.model.get_or_insert_with(|| c["model"].clone());
        if c["usage"].is_object() {
            self.usage = Some(c["usage"].clone());
        }
        let Some(choice) = c["choices"].get(0) else {
            return Ok(None);
        };
        if let Some(f) = choice["finish_reason"].as_str() {
            self.finish = Some(f.to_string());
        }
        let d = &choice["delta"];
        let mut shown = None;
        for k in ["reasoning", "reasoning_content"] {
            if let Some(r) = d[k].as_str().filter(|r| !r.is_empty()) {
                if self.reasoning.is_empty() {
                    shown = Some(Shown::Thinking);
                }
                self.reasoning.push_str(r);
            }
        }
        for t in d["tool_calls"].as_array().into_iter().flatten() {
            let i = t["index"].as_u64().unwrap_or(self.calls.len() as u64) as usize;
            if i > self.calls.len() {
                bail!("tool call {i} arrived before call {}", self.calls.len());
            }
            if i == self.calls.len() {
                self.calls.push(Call::default());
            }
            let call = &mut self.calls[i];
            if let Some(id) = t["id"].as_str() {
                call.id = id.to_string();
            }
            let f = &t["function"];
            if let Some(n) = f["name"].as_str().filter(|n| !n.is_empty()) {
                if call.name.is_empty() {
                    shown = Some(Shown::Tool(n.to_string()));
                }
                call.name.push_str(n);
            }
            call.args
                .push_str(f["arguments"].as_str().unwrap_or_default());
        }
        if let Some(t) = d["content"].as_str().filter(|t| !t.is_empty()) {
            self.text.push_str(t);
            return Ok(Some(Shown::Text(t.to_string())));
        }
        Ok(shown)
    }

    fn finish(self: Box<Self>) -> Result<Value> {
        let Some(finish) = self.finish else {
            return Err(StreamError {
                message: "the stream ended before a finish reason".into(),
                retryable: true,
            }
            .into());
        };
        let mut content = Vec::new();
        if !self.reasoning.is_empty() {
            content.push(json!({"type": REASONING, "text": self.reasoning}));
        }
        if !self.text.is_empty() {
            content.push(json!({"type": "text", "text": self.text}));
        }
        let cut_off = finish == "length";
        for (i, c) in self.calls.into_iter().enumerate() {
            if c.name.is_empty() {
                bail!("tool call {i} has no name");
            }
            // Arguments that are not JSON stay the string the model wrote:
            // the tool then refuses them and says so, and the model sees what
            // it sent. One cut off at the token limit is never run.
            let input = match c.args.trim() {
                "" => json!({}),
                a => serde_json::from_str::<Value>(a).unwrap_or_else(|_| {
                    if cut_off {
                        json!({})
                    } else {
                        json!(c.args)
                    }
                }),
            };
            let id = if c.id.is_empty() {
                format!("call_{i}")
            } else {
                c.id
            };
            content.push(json!({"type": "tool_use", "id": id, "name": c.name, "input": input}));
        }
        let has_calls = content.iter().any(|b| b["type"] == "tool_use");
        let stop = match finish.as_str() {
            "tool_calls" | "function_call" => "tool_use",
            // Some hosts end a turn that called tools with "stop".
            "stop" if has_calls => "tool_use",
            "stop" => "end_turn",
            "length" => "max_tokens",
            "content_filter" => "refusal",
            other => bail!("unknown finish reason {other:?}"),
        };
        let u = self.usage.unwrap_or(Value::Null);
        let n = |v: &Value| v.as_u64().unwrap_or(0);
        let cached = n(&u["prompt_tokens_details"]["cached_tokens"]);
        let mut usage = Map::new();
        usage.insert(
            "input_tokens".into(),
            json!(n(&u["prompt_tokens"]).saturating_sub(cached)),
        );
        usage.insert("output_tokens".into(), json!(n(&u["completion_tokens"])));
        usage.insert("cache_read_input_tokens".into(), json!(cached));
        usage.insert("cache_creation_input_tokens".into(), json!(0));
        if !u.is_object() {
            // Recorded, so a report can tell zero from unknown.
            usage.insert("unreported".into(), json!(true));
        }
        Ok(json!({
            "id": self.id.unwrap_or(Value::Null),
            "type": "message",
            "role": "assistant",
            "model": self.model.unwrap_or(Value::Null),
            "content": content,
            "stop_reason": stop,
            "usage": usage,
        }))
    }
}

/// A Chat Completions host.
pub struct Chat {
    name: String,
    agent: ureq::Agent,
    url: String,
    headers: Vec<(&'static str, String)>,
    config: HostConfig,
}

impl Chat {
    pub fn new(name: &str, config: HostConfig) -> Self {
        let mut headers = Vec::new();
        if let Some(k) = &config.key {
            headers.push(("authorization", format!("Bearer {k}")));
        }
        Self {
            name: name.to_string(),
            agent: http::agent(),
            url: format!("{}/chat/completions", config.base_url.trim_end_matches('/')),
            headers,
            config,
        }
    }
}

impl Model for Chat {
    fn send(&self, req: &Request, stop: &AtomicBool, on: &mut dyn FnMut(Shown)) -> Result<Value> {
        let effort = self.effort(req.settings.effort)?;
        let post = http::Post {
            agent: &self.agent,
            url: &self.url,
            headers: &self.headers,
            body: &body(req, effort)?,
            what: &self.name,
            explain: None,
        };
        http::stream(&post, stop, on, &|| Box::new(Events::default()))
    }

    fn effort(&self, e: Effort) -> Result<Option<&'static str>> {
        if self.config.reasoning_effort {
            if matches!(e, Effort::Xhigh | Effort::Max) && !self.config.effort_above_high {
                bail!(
                    "{} does not say it takes effort above high: set effort_above_high = true \
                     under [{}] in ~/.dizzi/providers.toml, or run at high",
                    self.name,
                    self.name
                );
            }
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

    fn assemble(chunks: &[Value]) -> (Result<Value>, Vec<Shown>) {
        let mut e = Box::new(Events::default());
        let mut shown = Vec::new();
        for c in chunks {
            if let Some(s) = e.feed(&c.to_string()).unwrap() {
                shown.push(s);
            }
        }
        e.feed("[DONE]").unwrap();
        (e.finish(), shown)
    }

    fn chunk(delta: Value, finish: Option<&str>) -> Value {
        json!({"id": "chatcmpl-1", "model": "qwen3:4b",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
    }

    #[test]
    fn a_streamed_tool_call_becomes_a_messages_answer() {
        // The shape Ollama 0.40 sends, reasoning first.
        let (m, shown) = assemble(&[
            chunk(
                json!({"role": "assistant", "content": "", "reasoning": "Okay"}),
                None,
            ),
            chunk(json!({"content": "", "reasoning": ", run it"}), None),
            chunk(json!({"content": "Running."}), None),
            chunk(
                json!({"tool_calls": [{"id": "call_a", "index": 0, "type": "function",
                    "function": {"name": "bash", "arguments": "{\"command\":"}}]}),
                None,
            ),
            chunk(
                json!({"tool_calls": [{"index": 0, "function": {"arguments": "\"echo hi\"}"}}]}),
                None,
            ),
            chunk(json!({}), Some("tool_calls")),
            json!({"choices": [], "usage": {"prompt_tokens": 140,
                "prompt_tokens_details": {"cached_tokens": 139}, "completion_tokens": 289}}),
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
        assert_eq!(m["stop_reason"], "tool_use");
        assert_eq!(m["model"], "qwen3:4b");
        assert_eq!(
            m["content"],
            json!([
                {"type": "reasoning", "text": "Okay, run it"},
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
            (&json!(1), &json!(139), &json!(289))
        );
        assert!(u.get("unreported").is_none());
    }

    #[test]
    fn finish_reasons_map_and_odd_answers_say_so() {
        let end = |f: &str, calls: bool| {
            let mut chunks = vec![chunk(json!({"content": "x"}), None)];
            if calls {
                chunks.push(chunk(
                    json!({"tool_calls": [{"index": 0, "function": {"name": "bash", "arguments": "{oops"}}]}),
                    None,
                ));
            }
            chunks.push(chunk(json!({}), Some(f)));
            assemble(&chunks).0
        };
        assert_eq!(end("stop", false).unwrap()["stop_reason"], "end_turn");
        // A tool call ended with "stop" still runs; bad JSON stays as written.
        let m = end("stop", true).unwrap();
        assert_eq!(m["stop_reason"], "tool_use");
        assert_eq!(m["content"][1]["input"], "{oops");
        assert_eq!(m["content"][1]["id"], "call_0");
        // Cut off at the limit: never run, so no input.
        let m = end("length", true).unwrap();
        assert_eq!(
            (&m["stop_reason"], &m["content"][1]["input"]),
            (&json!("max_tokens"), &json!({}))
        );
        assert_eq!(
            end("content_filter", false).unwrap()["stop_reason"],
            "refusal"
        );
        assert!(end("weird", false).is_err());
        // No usage chunk: recorded as unreported, not as zero.
        assert_eq!(end("stop", false).unwrap()["usage"]["unreported"], true);
        // A stream that stops before any finish reason is retried.
        let mut e = Box::new(Events::default());
        e.feed(&chunk(json!({"content": "x"}), None).to_string())
            .unwrap();
        let err = e.finish().unwrap_err();
        assert!(err.downcast_ref::<StreamError>().unwrap().retryable);
        let mut e = Events::default();
        assert!(e
            .feed(r#"{"error": {"message": "model not found"}}"#)
            .is_err());
    }

    #[test]
    fn the_conversation_translates_to_chat_messages() {
        let history = vec![
            json!({"role": "user", "content": "fix it"}),
            json!({"role": "assistant", "content": [
                {"type": "reasoning", "text": "hmm"},
                {"type": "text", "text": "Looking."},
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
        let m = messages("sys", &history).unwrap();
        assert_eq!(
            m,
            vec![
                json!({"role": "system", "content": "sys"}),
                json!({"role": "user", "content": "fix it"}),
                json!({"role": "assistant", "content": "Looking.", "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "bash", "arguments": "{\"command\":\"ls\"}"}},
                    {"id": "c2", "type": "function", "function": {"name": "bash", "arguments": "{oops"}},
                ]}),
                json!({"role": "tool", "tool_call_id": "c1", "content": "a.py"}),
                json!({"role": "tool", "tool_call_id": "c2", "content": "Error: bad input"}),
                json!({"role": "user", "content": "dizzi memory: a note\n\n<header>"}),
            ]
        );
        let web = vec![json!({"role": "assistant", "content": [{"type": "server_tool_use"}]})];
        assert!(messages("s", &web).is_err());
    }

    #[test]
    fn the_body_carries_functions_usage_and_effort_only_when_asked() {
        let s = Settings {
            provider: Provider::Chat("ollama".into()),
            model: "qwen3:4b".into(),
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
        let b = body(&r, None).unwrap();
        assert_eq!(b["model"], "qwen3:4b");
        assert_eq!(b["stream_options"]["include_usage"], true);
        assert_eq!(b["max_tokens"], 64_000);
        assert!(b.get("reasoning_effort").is_none());
        let f = &b["tools"][0];
        assert_eq!(f["type"], "function");
        assert_eq!(f["function"]["name"], "read_file");
        assert_eq!(f["function"]["parameters"]["type"], "object");
        assert_eq!(body(&r, Some("low")).unwrap()["reasoning_effort"], "low");
        assert_eq!(effort(Effort::Medium).unwrap(), "medium");
        // Above high an OpenAI-shaped gateway refuses, so it stays refused
        // unless the host opted into forwarding those levels.
        // Pure `effort` now maps every level; the host gate above decides.
        assert_eq!(effort(Effort::Max).unwrap(), "max");
        let ollama = crate::providers::resolve(
            "h",
            Some(
                &crate::providers::parse(
                    "[h]\nbase_url = \"http://x/v1\"\nreasoning_effort = true\neffort_above_high = true\n",
                )
                .unwrap()["h"],
            ),
            None,
        )
        .unwrap();
        let c = Chat::new("ollama", ollama);
        assert_eq!(c.effort(Effort::Max).unwrap().unwrap(), "max");
        assert_eq!(c.effort(Effort::Xhigh).unwrap().unwrap(), "xhigh");
    }
}
