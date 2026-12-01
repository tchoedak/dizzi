//! The conversation as the Messages API receives it. Pure: the live loop and
//! `noesis run --resume` both build it through these methods from the same
//! events, so a resumed history is the original byte for byte, as preserved
//! thinking and the prompt cache require.

use anyhow::Result;
use serde_json::{json, Value};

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

    /// A user message noesis wrote (tool results, gate feedback, a review's
    /// findings). Returns the content as sent, for the transcript.
    pub fn meta(&mut self, content: Vec<Value>) -> Value {
        let mut blocks = self.open_user(&content);
        blocks.extend(content);
        let c = Value::Array(blocks);
        self.messages
            .push(json!({"role": "user", "content": c.clone()}));
        c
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
}
