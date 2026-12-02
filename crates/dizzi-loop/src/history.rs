//! The conversation as the Messages API receives it. Pure: the live loop and
//! `dizzi run --resume` both build it through these methods from the same
//! events, so a resumed history is the original byte for byte, as preserved
//! thinking and the prompt cache require.

use std::borrow::Cow;

use anyhow::Result;
use serde_json::{json, Value};

use crate::api::Caps;

/// The result a tool call gets when the turn ended before it ran (a
/// refusal, or a session resumed after one).
pub const NOT_RUN: &str = "not run: the turn ended before this call ran";

#[derive(Debug, Clone, PartialEq)]
pub struct History {
    messages: Vec<Value>,
    /// Headers go in a turn-scoped system message (the model supports
    /// `clear_at`); otherwise they end the last user message.
    turn_scoped: bool,
}

impl History {
    pub fn new(turn_scoped: bool) -> Self {
        Self {
            messages: Vec::new(),
            turn_scoped,
        }
    }

    pub fn messages(&self) -> &[Value] {
        &self.messages
    }

    /// The last message's tool calls when nothing has answered them yet.
    pub fn unanswered(&self) -> Vec<String> {
        match self.messages.last() {
            Some(m) if m["role"] == "assistant" => m["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|b| b["type"] == "tool_use")
                .filter_map(|b| b["id"].as_str().map(str::to_string))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Before a user message: a header no response followed (its request
    /// failed) goes, since a system message cannot be followed by a user
    /// message and no thinking was made with it in view; and every call
    /// `content` leaves unanswered gets a "not run" result first.
    fn open_user(&mut self, content: &[Value]) -> Vec<Value> {
        if self.messages.last().is_some_and(|m| m["role"] == "system") {
            self.messages.pop();
        }
        let answered = |id: &str| {
            content
                .iter()
                .any(|b| b["type"] == "tool_result" && b["tool_use_id"] == id)
        };
        self.unanswered()
            .into_iter()
            .filter(|id| !answered(id))
            .map(|id| json!({"type": "tool_result", "tool_use_id": id, "content": NOT_RUN, "is_error": true}))
            .collect()
    }

    /// A human prompt: a plain string, unless calls were left unanswered,
    /// whose results then come first.
    pub fn human(&mut self, text: &str) {
        let mut blocks = self.open_user(&[]);
        let content = if blocks.is_empty() {
            json!(text)
        } else {
            blocks.push(json!({"type": "text", "text": text}));
            Value::Array(blocks)
        };
        self.messages
            .push(json!({"role": "user", "content": content}));
    }

    /// A user message dizzi wrote (tool results, gate feedback, a review's
    /// findings). Returns the content as sent, for the transcript.
    pub fn meta(&mut self, content: Vec<Value>) -> Value {
        let mut blocks = self.open_user(&content);
        blocks.extend(content);
        let c = Value::Array(blocks);
        self.messages
            .push(json!({"role": "user", "content": c.clone()}));
        c
    }

    /// Where the next headers go: a model switch can change it. Headers
    /// already in the history stay as they were sent.
    pub fn set_turn_scoped(&mut self, on: bool) {
        self.turn_scoped = on;
    }

    /// The workspace header for the next request.
    pub fn header(&mut self, text: &str) -> Result<()> {
        if self.turn_scoped {
            self.messages
                .push(json!({"role": "system", "clear_at": "next_user_message", "content": text}));
            return Ok(());
        }
        let Some(last) = self.messages.last_mut().filter(|m| m["role"] == "user") else {
            anyhow::bail!("the workspace header must follow a user message");
        };
        if let Some(t) = last["content"].as_str().map(str::to_string) {
            last["content"] = json!([{"type": "text", "text": t}]);
        }
        if let Some(blocks) = last["content"].as_array_mut() {
            blocks.push(json!({"type": "text", "text": text}));
        }
        Ok(())
    }

    /// A response's content, exactly as it came.
    pub fn assistant(&mut self, content: Value) {
        self.messages
            .push(json!({"role": "assistant", "content": content}));
    }
}

/// The history as a model with `caps` can take it, after a switch from a
/// model that had more. The stored history never changes, so a switch back
/// sends it as it was; this is only what one request carries, and it is the
/// history itself (borrowed) whenever nothing needs changing.
///
/// - Without turn-scoped system messages, headers the API would have
///   cleared go, and one still pending ends its user message.
/// - Without the web tools, their calls and results become text, so the
///   model still knows what was searched and found.
pub fn portable(messages: &[Value], caps: Caps) -> Cow<'_, [Value]> {
    let scoped = |m: &Value| m["role"] == "system" && m.get("clear_at").is_some();
    let web = |b: &Value| {
        b["type"] == "server_tool_use"
            || (b["type"]
                .as_str()
                .is_some_and(|t| t.ends_with("_tool_result"))
                && b["type"] != "tool_result")
    };
    let has_web = |m: &Value| m["content"].as_array().is_some_and(|c| c.iter().any(web));
    let change_scoped = !caps.turn_scoped_system && messages.iter().any(scoped);
    let change_web = !caps.web && messages.iter().any(has_web);
    if !change_scoped && !change_web {
        return Cow::Borrowed(messages);
    }
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    for (i, m) in messages.iter().enumerate() {
        if change_scoped && scoped(m) {
            let later_user = messages[i + 1..].iter().any(|n| n["role"] == "user");
            if !later_user {
                if let Some(last) = out.last_mut().filter(|l| l["role"] == "user") {
                    if let Some(t) = last["content"].as_str().map(str::to_string) {
                        last["content"] = json!([{"type": "text", "text": t}]);
                    }
                    if let Some(blocks) = last["content"].as_array_mut() {
                        blocks.push(json!({"type": "text", "text": m["content"]}));
                    }
                }
            }
            continue;
        }
        if change_web && has_web(m) {
            let mut m = m.clone();
            if let Some(blocks) = m["content"].as_array_mut() {
                for b in blocks.iter_mut().filter(|b| web(b)) {
                    *b = json!({"type": "text", "text": web_text(b)});
                }
            }
            out.push(m);
            continue;
        }
        out.push(m.clone());
    }
    Cow::Owned(out)
}

/// A provider-run tool's call or result, as text.
fn web_text(b: &Value) -> String {
    if b["type"] == "server_tool_use" {
        return format!("[{} {}]", b["name"].as_str().unwrap_or("tool"), b["input"]);
    }
    let c = &b["content"];
    match b["type"].as_str() {
        Some("web_search_tool_result") => {
            let found: Vec<String> = c
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|r| {
                    Some(format!(
                        "- {} ({})",
                        r["title"].as_str().unwrap_or(""),
                        r["url"].as_str()?
                    ))
                })
                .collect();
            if found.is_empty() {
                format!("[web_search result: {c}]")
            } else {
                format!("[web_search results]\n{}", found.join("\n"))
            }
        }
        Some("web_fetch_tool_result") => match c["content"]["source"]["data"].as_str() {
            Some(text) => format!("[web_fetch {}]\n{text}", c["url"].as_str().unwrap_or("")),
            None => format!("[web_fetch result: {c}]"),
        },
        // Code execution (dynamic filtering): what it printed, when plain.
        t => match c["stdout"].as_str().filter(|s| !s.is_empty()) {
            Some(out) => format!("[{}]\n{out}", t.unwrap_or("tool_result")),
            None => format!("[{}: {c}]", t.unwrap_or("tool_result")),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str) -> Value {
        json!({"type": "tool_use", "id": id, "name": "bash", "input": {}})
    }

    #[test]
    fn a_prompt_after_unanswered_calls_answers_them_first() {
        let mut h = History::new(true);
        h.human("go");
        h.assistant(json!([call("t1")]));
        assert_eq!(h.unanswered(), vec!["t1"]);
        h.human("next");
        let c = &h.messages()[2]["content"];
        assert_eq!(c[0]["tool_use_id"], "t1");
        assert_eq!(c[0]["content"], NOT_RUN);
        assert_eq!(c[1]["text"], "next");
        assert!(h.unanswered().is_empty());
    }

    #[test]
    fn results_that_answer_every_call_get_nothing_added() {
        let mut h = History::new(true);
        h.human("go");
        h.assistant(json!([call("t1"), call("t2")]));
        let r = |id: &str| json!({"type": "tool_result", "tool_use_id": id, "content": "ok"});
        let sent = h.meta(vec![r("t1"), r("t2")]);
        assert_eq!(sent.as_array().unwrap().len(), 2);
        // A wake after a refusal: the refused call is answered first.
        h.assistant(json!([call("t3")]));
        let sent = h.meta(vec![json!({"type": "text", "text": "review"})]);
        assert_eq!(sent[0]["tool_use_id"], "t3");
        assert_eq!(sent[1]["text"], "review");
    }

    #[test]
    fn a_header_no_response_followed_is_dropped_before_the_next_user_message() {
        let mut h = History::new(true);
        h.human("first");
        h.header("header 1").unwrap();
        h.human("second");
        let roles: Vec<&str> = h
            .messages()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["user", "user"]);
    }

    #[test]
    fn without_turn_scoped_messages_the_header_ends_the_user_message() {
        let mut h = History::new(false);
        assert!(h.header("h").is_err());
        h.human("hello");
        h.header("h").unwrap();
        assert_eq!(
            h.messages()[0]["content"],
            json!([{"type": "text", "text": "hello"}, {"type": "text", "text": "h"}])
        );
    }

    #[test]
    fn a_model_with_fewer_caps_gets_a_portable_history_and_the_rest_get_it_as_is() {
        let all = Caps {
            web: true,
            turn_scoped_system: true,
        };
        let none = Caps {
            web: false,
            turn_scoped_system: false,
        };
        let mut h = History::new(true);
        h.human("look it up");
        h.header("header 1").unwrap();
        h.assistant(json!([
            {"type": "server_tool_use", "id": "s1", "name": "web_search", "input": {"query": "q"}},
            {"type": "web_search_tool_result", "tool_use_id": "s1",
             "content": [{"type": "web_search_result", "title": "T", "url": "https://e.com", "encrypted_content": "x"}]},
            {"type": "text", "text": "Found it."},
        ]));
        h.human("next");
        h.header("header 2").unwrap();
        assert!(matches!(portable(h.messages(), all), Cow::Borrowed(_)));
        let p = portable(h.messages(), none);
        let roles: Vec<&str> = p.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["user", "assistant", "user"]);
        assert_eq!(
            p[1]["content"],
            json!([
                {"type": "text", "text": "[web_search {\"query\":\"q\"}]"},
                {"type": "text", "text": "[web_search results]\n- T (https://e.com)"},
                {"type": "text", "text": "Found it."},
            ])
        );
        // The pending header ends the last user message.
        assert_eq!(
            p[2]["content"],
            json!([{"type": "text", "text": "next"}, {"type": "text", "text": "header 2"}])
        );
        let code = json!({"type": "code_execution_tool_result", "tool_use_id": "s2",
            "content": {"stdout": "printed", "stderr": "", "return_code": 0}});
        assert_eq!(web_text(&code), "[code_execution_tool_result]\nprinted");
        // Only what the model lacks changes.
        let web_only = portable(
            h.messages(),
            Caps {
                web: false,
                turn_scoped_system: true,
            },
        );
        assert_eq!(web_only.len(), 5);
        // After a switch, new headers end the user message.
        h.set_turn_scoped(false);
        h.human("third");
        h.header("header 3").unwrap();
        assert_eq!(
            h.messages().last().unwrap()["content"][1]["text"],
            "header 3"
        );
    }
}
