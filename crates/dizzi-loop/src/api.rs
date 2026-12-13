//! The model, provider-neutral: what dizzi asks of any model API, the
//! session's settings, and token accounting. The conversation is kept in
//! the Messages API's shape (content blocks), which the transcript, dizzid's
//! readers and resume already use; each provider translates it at its edge.

use std::str::FromStr;
use std::sync::atomic::AtomicBool;

use anyhow::{anyhow, bail, Result};
use serde_json::Value;

use crate::sse::Shown;

pub const DEFAULT_MODEL: &str = "claude-opus-5-5";
/// Responses stream, so HTTP timeouts do not bound this: room for a long
/// turn without cutting it off.
pub const DEFAULT_MAX_TOKENS: u32 = 64_000;

/// Anything that answers a request: a provider's API, or a script in tests.
/// `on` is told what to show while the response arrives; the return value is
/// the whole message in the Messages API's shape, as a non-streaming request
/// would have returned it.
pub trait Model: Send + Sync {
    /// Sends one request, showing its events through `on`. Once `stop` is
    /// set, it gives up at the next event or retry with `Interrupted`, which
    /// closes the connection, so the API stops generating.
    fn send(&self, req: &Request, stop: &AtomicBool, on: &mut dyn FnMut(Shown)) -> Result<Value>;

    /// The value `e` is sent as, `None` if this provider sends no effort,
    /// or an error if it has no level for `e`. Checked at startup.
    fn effort(&self, e: Effort) -> Result<Option<&'static str>> {
        Ok(Some(e.as_str()))
    }
}

/// Dollars per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    /// Cached input; the input price when not given.
    pub cache_read: Option<f64>,
}

/// How a session's tokens turn into dollars.
#[derive(Debug, Clone, PartialEq)]
pub enum Pricing {
    /// Anthropic's list prices for this model, if listed.
    Anthropic(String),
    PerMillion(Price),
    /// A model on this machine.
    Free,
    /// Paid by the human's subscription (a ChatGPT plan), not per token.
    Plan,
    Unknown,
}

impl Pricing {
    /// `None` when the price, or the token counts, are not known.
    pub fn dollars(&self, u: &Usage) -> Option<f64> {
        if u.unreported {
            return None;
        }
        match self {
            Pricing::Anthropic(model) => u.dollars(model),
            Pricing::PerMillion(p) => {
                let m = 1_000_000.0;
                Some(
                    (u.input + u.cache_write) as f64 * p.input / m
                        + u.output as f64 * p.output / m
                        + u.cache_read as f64 * p.cache_read.unwrap_or(p.input) / m,
                )
            }
            Pricing::Free => Some(0.0),
            // Not $0.00: the plan's limits are spent, which is not free.
            Pricing::Plan | Pricing::Unknown => None,
        }
    }
}

/// One request, before any provider has shaped it.
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    pub settings: &'a Settings,
    pub system: &'a str,
    /// dizzi's own tools, as Messages API definitions. The provider adds
    /// any it runs itself (the web tools) when `settings.web` is set.
    pub tools: &'a Value,
    pub messages: &'a [Value],
}

/// Who serves the model. Written to the transcript, so a resumed session
/// goes back to the same one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Provider {
    Anthropic,
    /// OpenAI's Responses API.
    OpenAI,
    /// OpenAI's Responses API on the human's ChatGPT plan, signed in
    /// through the browser (`chatgpt.rs`).
    ChatGPT,
    /// A host with an OpenAI-compatible Chat Completions API, by its name in
    /// `~/.dizzi/providers.toml` (`ollama` is built in).
    Chat(String),
}

impl Provider {
    pub fn name(&self) -> &str {
        match self {
            Provider::Anthropic => "anthropic",
            Provider::OpenAI => "openai",
            Provider::ChatGPT => "chatgpt",
            Provider::Chat(n) => n,
        }
    }

    /// What `model` can do with this provider.
    pub fn caps(&self, model: &str) -> Caps {
        match self {
            Provider::Anthropic => crate::anthropic::caps(model),
            Provider::OpenAI | Provider::ChatGPT => crate::responses::CAPS,
            Provider::Chat(_) => crate::chat::CAPS,
        }
    }
}

impl FromStr for Provider {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        if s == "anthropic" {
            return Ok(Provider::Anthropic);
        }
        if s == "openai" {
            return Ok(Provider::OpenAI);
        }
        if s == "chatgpt" {
            return Ok(Provider::ChatGPT);
        }
        let valid = !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if !valid {
            bail!("{s:?} is not a provider name (lowercase letters, digits and -)");
        }
        Ok(Provider::Chat(s.to_string()))
    }
}

/// `provider:model`, or a bare model name, which is Anthropic's.
pub fn parse_model(s: &str) -> Result<(Provider, String)> {
    let (provider, name) = match s.split_once(':') {
        Some((p, m)) => (p.parse()?, m),
        None => (Provider::Anthropic, s),
    };
    if name.trim().is_empty() {
        bail!("{s:?} names no model");
    }
    Ok((provider, name.to_string()))
}

/// What a model can do, which shapes the tool list and the history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    /// Web search and fetch, run by the provider.
    pub web: bool,
    /// System messages inside the conversation that clear at the next user
    /// message, which carry the workspace header.
    pub turn_scoped_system: bool,
}

/// How hard the model works on a request. Each provider maps these to its
/// own levels, and refuses one it has no level for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    pub const ALL: [Effort; 5] = [
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::Xhigh,
        Effort::Max,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Xhigh => "xhigh",
            Effort::Max => "max",
        }
    }
}

impl FromStr for Effort {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Effort::ALL
            .into_iter()
            .find(|e| e.as_str() == s)
            .ok_or_else(|| anyhow!("effort must be low, medium, high, xhigh or max, not {s:?}"))
    }
}

impl std::fmt::Display for Effort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub provider: Provider,
    /// The model's name at its provider.
    pub model: String,
    pub effort: Effort,
    pub max_tokens: u32,
    /// The provider's web tools (search and fetch) are offered. Part of
    /// the tool list, so fixed for a session: changing it would drop the
    /// session's thinking.
    pub web: bool,
}

impl Settings {
    pub fn caps(&self) -> Caps {
        self.provider.caps(&self.model)
    }

    /// The model as the human names it: bare for Anthropic, which is the
    /// default, `provider:model` otherwise.
    pub fn model_label(&self) -> String {
        match &self.provider {
            Provider::Anthropic => self.model.clone(),
            p => format!("{}:{}", p.name(), self.model),
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            provider: Provider::Anthropic,
            model: DEFAULT_MODEL.into(),
            effort: Effort::High,
            max_tokens: DEFAULT_MAX_TOKENS,
            web: true,
        }
    }
}

/// The tokens one model used in a session. A session that switched models
/// has one per model, so each is priced at its own rates.
#[derive(Debug, Clone, PartialEq)]
pub struct Spent {
    pub provider: Provider,
    pub model: String,
    pub usage: Usage,
}

/// Adds `u` to what `s`'s model has spent.
pub fn spend(spent: &mut Vec<Spent>, s: &Settings, u: Usage) {
    match spent
        .iter_mut()
        .find(|x| x.provider == s.provider && x.model == s.model)
    {
        Some(x) => x.usage.add(u),
        None => spent.push(Spent {
            provider: s.provider.clone(),
            model: s.model.clone(),
            usage: u,
        }),
    }
}

/// Tokens used, and their estimated cost where the model's price is known.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// The part of `cache_write` cached for an hour, at 2x input instead of
    /// 1.25x. Claude Code uses it; `dizzi run` does not.
    pub cache_write_1h: u64,
    /// Server-side web searches, billed apart from tokens.
    pub web_searches: u64,
    /// A response came without token counts (some Chat Completions hosts),
    /// so these are a floor and no price is given.
    pub unreported: bool,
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
            unreported: u["unreported"] == true,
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
        self.unreported |= o.unreported;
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
    use serde_json::json;

    #[test]
    fn models_parse_with_or_without_a_provider() {
        assert_eq!(
            parse_model("claude-opus-5-5").unwrap(),
            (Provider::Anthropic, "claude-opus-5-5".into())
        );
        assert_eq!(
            parse_model("anthropic:claude-sonnet-5-5").unwrap(),
            (Provider::Anthropic, "claude-sonnet-5-5".into())
        );
        // Ollama's tags keep their colon.
        assert_eq!(
            parse_model("ollama:qwen3:4b").unwrap(),
            (Provider::Chat("ollama".into()), "qwen3:4b".into())
        );
        assert_eq!(
            parse_model("openai:gpt-x").unwrap(),
            (Provider::OpenAI, "gpt-x".into())
        );
        assert_eq!(
            parse_model("chatgpt:gpt-x").unwrap(),
            (Provider::ChatGPT, "gpt-x".into())
        );
        assert_eq!(Provider::ChatGPT.name(), "chatgpt");
        assert!(parse_model("Bad Name:m").is_err());
        assert!(parse_model("anthropic:").is_err());
        let s = Settings {
            provider: Provider::Chat("ollama".into()),
            model: "qwen3:4b".into(),
            ..Settings::default()
        };
        assert_eq!(s.model_label(), "ollama:qwen3:4b");
        assert!(!s.caps().web);
    }

    #[test]
    fn pricing_covers_listed_per_million_free_and_unreported() {
        let u = Usage {
            input: 1_000_000,
            output: 1_000_000,
            cache_read: 1_000_000,
            ..Usage::default()
        };
        let p = Pricing::PerMillion(Price {
            input: 1.0,
            output: 2.0,
            cache_read: None,
        });
        assert_eq!(p.dollars(&u), Some(4.0));
        assert_eq!(Pricing::Free.dollars(&u), Some(0.0));
        assert_eq!(Pricing::Unknown.dollars(&u), None);
        assert_eq!(Pricing::Plan.dollars(&u), None, "a plan is not free");
        assert_eq!(
            Pricing::Anthropic("claude-opus-5-5".into()).dollars(&u),
            u.dollars("claude-opus-5-5")
        );
        let mut total = u;
        total.add(Usage::of(
            &serde_json::json!({"usage": {"unreported": true}}),
        ));
        assert_eq!(Pricing::Free.dollars(&total), None);
    }

    #[test]
    fn efforts_round_trip_and_reject_the_unknown() {
        for e in Effort::ALL {
            assert_eq!(e.as_str().parse::<Effort>().unwrap(), e);
        }
        assert!("extreme".parse::<Effort>().is_err());
        assert!(Effort::Low < Effort::Max);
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
    }
}
