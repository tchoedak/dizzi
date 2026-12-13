//! The Messages API's streaming events (server-sent events), assembled into
//! the message a non-streaming request would have returned, so everything
//! after the model call (history, transcript, caching, preserved thinking)
//! is the same with or without streaming. Pure: no IO.
//!
//! `encode` is the inverse, for tests and stub servers: a whole message as
//! the event stream the API would send for it.

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Map, Value};

/// What the human can be shown while a response streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shown {
    /// A piece of a text block.
    Text(String),
    /// A call the API ran itself (a web search or fetch), once its input
    /// is complete: the tool's name and what it searched or fetched.
    ServerCall(String, String),
    /// The model started thinking (the thinking itself is not displayed).
    Thinking,
    /// The model started a tool call.
    Tool(String),
    /// The stream broke and the request is being sent again; what was shown
    /// of the broken attempt is not part of the conversation.
    Retry(String),
}

/// An error the API sent inside a stream, or a stream that broke off.
#[derive(Debug)]
pub struct StreamError {
    pub message: String,
    /// Sending the whole request again may succeed.
    pub retryable: bool,
}

impl std::fmt::Display for StreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StreamError {}

/// Builds one message from its events, in order.
#[derive(Default)]
pub struct Accumulator {
    message: Option<Value>,
    /// Tool input JSON as it arrives, per content block index.
    partial: Vec<String>,
    done: bool,
}

impl Accumulator {
    /// Feeds one event's data. Returns what to show for it, if anything.
    pub fn feed(&mut self, ev: &Value) -> Result<Option<Shown>> {
        if self.done {
            bail!("an event arrived after message_stop");
        }
        let kind = ev["type"].as_str().unwrap_or("");
        match kind {
            "message_start" => {
                let m = ev["message"].clone();
                if !m.is_object() {
                    bail!("message_start without a message");
                }
                self.message = Some(m);
                Ok(None)
            }
            "content_block_start" => {
                let i = index(ev)?;
                let block = ev["content_block"].clone();
                let content = self.content()?;
                if i != content.len() {
                    bail!("content block {i} started out of order");
                }
                let shown = match block["type"].as_str() {
                    Some("thinking") | Some("redacted_thinking") => Some(Shown::Thinking),
                    Some("tool_use") | Some("server_tool_use") => Some(Shown::Tool(
                        block["name"].as_str().unwrap_or("?").to_string(),
                    )),
                    _ => None,
                };
                content.push(block);
                self.partial.push(String::new());
                Ok(shown)
            }
            "content_block_delta" => {
                let i = index(ev)?;
                let d = &ev["delta"];
                let block = self
                    .content()?
                    .get_mut(i)
                    .ok_or_else(|| anyhow!("a delta for content block {i}, which never started"))?;
                let s = |k: &str| d[k].as_str().unwrap_or("").to_string();
                match d["type"].as_str().unwrap_or("") {
                    "text_delta" => {
                        let t = s("text");
                        append(block, "text", &t);
                        return Ok(Some(Shown::Text(t)));
                    }
                    "thinking_delta" => append(block, "thinking", &s("thinking")),
                    "signature_delta" => block["signature"] = json!(s("signature")),
                    "input_json_delta" => self.partial[i].push_str(&s("partial_json")),
                    "citations_delta" => {
                        if !block["citations"].is_array() {
                            block["citations"] = json!([]);
                        }
                        block["citations"]
                            .as_array_mut()
                            .expect("an array")
                            .push(d["citation"].clone());
                    }
                    other => bail!("unknown delta type {other:?} in content block {i}"),
                }
                Ok(None)
            }
            "content_block_stop" => {
                let i = index(ev)?;
                let raw = self.partial.get(i).cloned().unwrap_or_default();
                let block = self
                    .content()?
                    .get(i)
                    .ok_or_else(|| anyhow!("content block {i} stopped but never started"))?;
                if block["type"] != "server_tool_use" {
                    return Ok(None);
                }
                // Only for display; the input itself is parsed in `finish`.
                // A call made from the API's own code arrives whole, with
                // no deltas.
                let input: Value = if raw.is_empty() {
                    block["input"].clone()
                } else {
                    serde_json::from_str(&raw).unwrap_or(Value::Null)
                };
                let what = input["query"].as_str().or(input["url"].as_str());
                Ok(what.map(|w| {
                    Shown::ServerCall(
                        block["name"].as_str().unwrap_or("?").to_string(),
                        w.to_string(),
                    )
                }))
            }
            "message_delta" => {
                let m = self.message_mut()?;
                if let Some(delta) = ev["delta"].as_object() {
                    for (k, v) in delta {
                        m[k] = v.clone();
                    }
                }
                if let Some(u) = ev["usage"].as_object() {
                    if !m["usage"].is_object() {
                        m["usage"] = Value::Object(Map::new());
                    }
                    for (k, v) in u {
                        m["usage"][k] = v.clone();
                    }
                }
                Ok(None)
            }
            "message_stop" => {
                self.done = true;
                Ok(None)
            }
            "error"
                if ev["error"]["type"]
                    .as_str()
                    .is_some_and(crate::failover::exhausted_code) =>
            {
                Err(crate::failover::Exhausted {
                    what: "the Messages API".into(),
                    why: ev["error"]["message"].as_str().unwrap_or("").to_string(),
                }
                .into())
            }
            "error" => Err(StreamError {
                message: format!(
                    "the API sent an error mid-stream: {}: {}",
                    ev["error"]["type"].as_str().unwrap_or("error"),
                    ev["error"]["message"].as_str().unwrap_or("")
                ),
                retryable: matches!(
                    ev["error"]["type"].as_str(),
                    Some("overloaded_error") | Some("api_error") | Some("rate_limit_error")
                ),
            }
            .into()),
            // `ping`, and event types added later: nothing to assemble.
            _ => Ok(None),
        }
    }

    /// The finished message. Tool inputs are parsed here, once the stop
    /// reason is known: an input cut off at `max_tokens` becomes `{}` (the
    /// loop never runs such a call); any other unparseable input is an error.
    pub fn finish(mut self) -> Result<Value> {
        if !self.done {
            return Err(StreamError {
                message: "the stream ended before message_stop".into(),
                retryable: true,
            }
            .into());
        }
        let partial = std::mem::take(&mut self.partial);
        let mut m = self
            .message
            .take()
            .ok_or_else(|| anyhow!("no message_start"))?;
        let cut_off = m["stop_reason"] == "max_tokens";
        let content = m["content"]
            .as_array_mut()
            .expect("content checked at start");
        for (block, raw) in content.iter_mut().zip(partial) {
            if raw.is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(&raw) {
                Ok(v) => block["input"] = v,
                Err(_) if cut_off => block["input"] = json!({}),
                Err(e) => bail!(
                    "the input of tool call {} is not valid JSON: {e}",
                    block["id"].as_str().unwrap_or("?")
                ),
            }
        }
        Ok(m)
    }

    fn message_mut(&mut self) -> Result<&mut Value> {
        self.message
            .as_mut()
            .ok_or_else(|| anyhow!("an event arrived before message_start"))
    }

    fn content(&mut self) -> Result<&mut Vec<Value>> {
        let m = self.message_mut()?;
        if !m["content"].is_array() {
            m["content"] = json!([]);
        }
        Ok(m["content"].as_array_mut().expect("an array"))
    }
}

fn index(ev: &Value) -> Result<usize> {
    ev["index"]
        .as_u64()
        .map(|i| i as usize)
        .ok_or_else(|| anyhow!("{} without an index", ev["type"]))
}

fn append(block: &mut Value, key: &str, more: &str) {
    let mut s = block[key].as_str().unwrap_or("").to_string();
    s.push_str(more);
    block[key] = json!(s);
}

/// The `data:` payloads of a server-sent event stream, in order. `event:`
/// lines repeat the payload's own `type`, and comments are skipped.
pub fn data_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(str::trim)
}

/// A whole message as the event stream the API sends for it: text, thinking
/// and tool input in more than one delta each, so a decoder that drops or
/// reorders pieces fails its tests.
pub fn encode(message: &Value) -> String {
    let mut events = Vec::new();
    let mut start = message.clone();
    start["content"] = json!([]);
    start["stop_reason"] = Value::Null;
    let usage = message["usage"].clone();
    start["usage"] = usage.clone();
    start["usage"]["output_tokens"] = json!(1);
    events.push(json!({"type": "message_start", "message": start}));
    events.push(json!({"type": "ping"}));
    for (i, b) in message["content"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .enumerate()
    {
        let halves = |s: &str| -> Vec<String> {
            let mid = s
                .char_indices()
                .nth(s.chars().count() / 2)
                .map_or(s.len(), |(i, _)| i);
            vec![s[..mid].to_string(), s[mid..].to_string()]
        };
        let delta = |d: Value| json!({"type": "content_block_delta", "index": i, "delta": d});
        match b["type"].as_str() {
            Some("text") => {
                let mut empty = b.clone();
                empty["text"] = json!("");
                events.push(
                    json!({"type": "content_block_start", "index": i, "content_block": empty}),
                );
                for h in halves(b["text"].as_str().unwrap_or("")) {
                    events.push(delta(json!({"type": "text_delta", "text": h})));
                }
            }
            Some("thinking") => {
                let mut empty = b.clone();
                empty["thinking"] = json!("");
                empty["signature"] = json!("");
                events.push(
                    json!({"type": "content_block_start", "index": i, "content_block": empty}),
                );
                for h in halves(b["thinking"].as_str().unwrap_or("")) {
                    events.push(delta(json!({"type": "thinking_delta", "thinking": h})));
                }
                events.push(delta(
                    json!({"type": "signature_delta", "signature": b["signature"]}),
                ));
            }
            Some("tool_use") | Some("server_tool_use") => {
                let mut empty = b.clone();
                empty["input"] = json!({});
                events.push(
                    json!({"type": "content_block_start", "index": i, "content_block": empty}),
                );
                for h in halves(&b["input"].to_string()) {
                    events.push(delta(
                        json!({"type": "input_json_delta", "partial_json": h}),
                    ));
                }
            }
            _ => {
                events.push(json!({"type": "content_block_start", "index": i, "content_block": b}))
            }
        }
        events.push(json!({"type": "content_block_stop", "index": i}));
    }
    let mut d = Map::new();
    for k in ["stop_reason", "stop_sequence", "stop_details"] {
        if let Some(v) = message.get(k) {
            d.insert(k.into(), v.clone());
        }
    }
    events.push(json!({"type": "message_delta", "delta": d, "usage": {"output_tokens": usage["output_tokens"]}}));
    events.push(json!({"type": "message_stop"}));
    events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap_or("")))
        .collect()
}

/// Decodes a whole event stream at once, calling `on` for what it shows.
pub fn decode(text: &str, on: &mut dyn FnMut(Shown)) -> Result<Value> {
    let mut acc = Accumulator::default();
    for data in data_lines(text) {
        let ev: Value =
            serde_json::from_str(data).map_err(|e| anyhow!("an event is not JSON: {e}"))?;
        if let Some(s) = acc.feed(&ev)? {
            on(s);
        }
    }
    acc.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message() -> Value {
        json!({
            "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-opus-5-5",
            "content": [
                {"type": "thinking", "thinking": "", "signature": "sig-abc"},
                {"type": "text", "text": "Café: the file."},
                {"type": "tool_use", "id": "toolu_1", "name": "read_file",
                 "input": {"path": "src/a.rs", "offset": null, "limit": null}},
                {"type": "fallback", "model": "claude-opus-5"}
            ],
            "stop_reason": "tool_use", "stop_sequence": null,
            "usage": {"input_tokens": 10, "output_tokens": 42,
                      "cache_read_input_tokens": 5, "cache_creation_input_tokens": 0}
        })
    }

    #[test]
    fn a_stream_assembles_into_the_message_it_encodes() {
        let mut shown = Vec::new();
        let m = decode(&encode(&message()), &mut |s| shown.push(s)).unwrap();
        assert_eq!(m, message());
        assert_eq!(
            shown,
            vec![
                Shown::Thinking,
                Shown::Text("Café: t".into()),
                Shown::Text("he file.".into()),
                Shown::Tool("read_file".into()),
            ]
        );
    }

    #[test]
    fn a_server_side_web_search_assembles_and_shows_as_a_tool() {
        let m = json!({
            "id": "msg_2", "type": "message", "role": "assistant", "model": "claude-opus-5-5",
            "content": [
                {"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search",
                 "input": {"query": "rust 1.80 release notes"}},
                {"type": "web_search_tool_result", "tool_use_id": "srvtoolu_1",
                 "content": [{"type": "web_search_result", "url": "https://example.com",
                     "title": "Rust 1.80", "encrypted_content": "enc", "page_age": null}]},
                {"type": "text", "text": "It stabilized LazyLock."}
            ],
            "stop_reason": "end_turn", "stop_sequence": null,
            "usage": {"input_tokens": 10, "output_tokens": 42, "cache_read_input_tokens": 0,
                      "cache_creation_input_tokens": 0,
                      "server_tool_use": {"web_search_requests": 1}}
        });
        let mut shown = Vec::new();
        let got = decode(&encode(&m), &mut |s| shown.push(s)).unwrap();
        assert_eq!(got["content"], m["content"]);
        assert_eq!(
            shown[..2],
            [
                Shown::Tool("web_search".into()),
                Shown::ServerCall("web_search".into(), "rust 1.80 release notes".into())
            ]
        );
    }

    #[test]
    fn a_search_called_from_the_apis_code_arrives_whole_and_still_shows() {
        let mut acc = Accumulator::default();
        acc.feed(&json!({"type": "message_start", "message": {"content": []}}))
            .unwrap();
        acc.feed(
            &json!({"type": "content_block_start", "index": 0, "content_block":
            {"type": "server_tool_use", "id": "s", "name": "web_search",
             "input": {"query": "crossterm latest"}}}),
        )
        .unwrap();
        let shown = acc
            .feed(&json!({"type": "content_block_stop", "index": 0}))
            .unwrap();
        assert_eq!(
            shown,
            Some(Shown::ServerCall(
                "web_search".into(),
                "crossterm latest".into()
            ))
        );
    }

    #[test]
    fn a_broken_or_failed_stream_is_an_error_never_a_partial_message() {
        let full = encode(&message());
        let cut = &full[..full.find("message_delta").unwrap()];
        let e = decode(cut, &mut |_| {}).unwrap_err();
        let se = e.downcast_ref::<StreamError>().unwrap();
        assert!(
            se.retryable && se.message.contains("before message_stop"),
            "{e}"
        );

        let overloaded = format!(
            "{}event: error\ndata: {}\n\n",
            &full[..full.find("content_block_start").unwrap()],
            json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}})
        );
        let e = decode(&overloaded, &mut |_| {}).unwrap_err();
        let se = e.downcast_ref::<StreamError>().unwrap();
        assert!(se.retryable && se.message.contains("Overloaded"), "{e}");

        let billing = overloaded.replace("overloaded_error", "billing_error");
        let e = decode(&billing, &mut |_| {}).unwrap_err();
        assert!(e.is::<crate::failover::Exhausted>(), "{e:#}");

        let bad = full.replace("\"text_delta\"", "\"sparkle_delta\"");
        assert!(decode(&bad, &mut |_| {})
            .unwrap_err()
            .to_string()
            .contains("unknown delta type"));
    }

    #[test]
    fn a_tool_input_cut_off_at_max_tokens_is_empty_and_otherwise_an_error() {
        let mut acc = Accumulator::default();
        let start =
            json!({"type": "message_start", "message": {"id": "m", "content": [], "usage": {}}});
        acc.feed(&start).unwrap();
        acc.feed(&json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "tool_use", "id": "toolu_1", "name": "write_file", "input": {}}}))
            .unwrap();
        acc.feed(&json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "input_json_delta", "partial_json": "{\"path\": \"a.t"}}))
            .unwrap();
        let mut cut = acc_clone(&acc);
        cut.feed(&json!({"type": "message_delta", "delta": {"stop_reason": "max_tokens"}}))
            .unwrap();
        cut.feed(&json!({"type": "message_stop"})).unwrap();
        assert_eq!(cut.finish().unwrap()["content"][0]["input"], json!({}));

        acc.feed(&json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}}))
            .unwrap();
        acc.feed(&json!({"type": "message_stop"})).unwrap();
        assert!(acc
            .finish()
            .unwrap_err()
            .to_string()
            .contains("not valid JSON"));
    }

    fn acc_clone(a: &Accumulator) -> Accumulator {
        Accumulator {
            message: a.message.clone(),
            partial: a.partial.clone(),
            done: a.done,
        }
    }
}
