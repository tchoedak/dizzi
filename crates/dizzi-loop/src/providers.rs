//! Model hosts: `~/.dizzi/providers.toml`, one table per host,
//! and its key in `~/.dizzi/<name>-key` (never in the TOML, so the file can
//! be shared; the sandbox keeps commands from reading any `*-key` there).
//!
//! ```toml
//! [openrouter]
//! base_url = "https://openrouter.ai/api/v1"
//! reasoning_effort = true          # send --effort as reasoning_effort
//! [openrouter.prices."qwen/qwen3-coder"]
//! input = 0.22                     # dollars per million tokens
//! output = 0.95
//! cache_read = 0.02                # optional; defaults to input
//! ```
//!
//! `ollama` is built in (`http://localhost:11434/v1`, free, effort not
//! sent), and so is `openai` (the Responses API at
//! `https://api.openai.com/v1`, effort sent, a key required); a table for
//! either overrides those. `[openai] base_url` points at another host that
//! serves the Responses API, which then needs no key.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::api::{Price, Pricing, Provider};

pub const FILE: &str = "providers.toml";
pub const OLLAMA: &str = "ollama";
const OLLAMA_URL: &str = "http://localhost:11434/v1";
pub const OPENAI: &str = "openai";
const OPENAI_URL: &str = "https://api.openai.com/v1";

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub base_url: Option<String>,
    pub reasoning_effort: Option<bool>,
    /// Every model is free (a host on this machine).
    pub free: Option<bool>,
    #[serde(default)]
    pub prices: BTreeMap<String, Price>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HostConfig {
    pub base_url: String,
    pub key: Option<String>,
    /// Send `--effort` as `reasoning_effort`. Off by default: hosts refuse
    /// it for models that do not think (Ollama returns 400).
    pub reasoning_effort: bool,
    pub free: bool,
    pub prices: BTreeMap<String, Price>,
}

impl HostConfig {
    pub fn pricing(&self, model: &str) -> Pricing {
        if self.free {
            return Pricing::Free;
        }
        self.prices
            .get(model)
            .map_or(Pricing::Unknown, |p| Pricing::PerMillion(*p))
    }
}

pub fn parse(text: &str) -> Result<BTreeMap<String, Entry>> {
    let entries: BTreeMap<String, Entry> = toml::from_str(text)?;
    for name in entries.keys() {
        match name.parse::<Provider>()? {
            Provider::Chat(_) | Provider::OpenAI => {}
            Provider::Anthropic => {
                bail!("[{name}] is not configured here: the Anthropic key is ANTHROPIC_API_KEY")
            }
        }
    }
    Ok(entries)
}

/// The host `name`, from its entry (if any) over the built-in defaults.
pub fn resolve(name: &str, entry: Option<&Entry>, key: Option<String>) -> Result<HostConfig> {
    let entry = entry.cloned().unwrap_or_default();
    let base_url = match (entry.base_url, name) {
        (Some(u), _) => u,
        (None, OLLAMA) => OLLAMA_URL.into(),
        (None, OPENAI) => OPENAI_URL.into(),
        (None, _) => bail!(
            "no base_url for {name}: add [{name}] with base_url = \"https://.../v1\" to ~/.dizzi/{FILE}"
        ),
    };
    Ok(HostConfig {
        base_url,
        key,
        reasoning_effort: entry.reasoning_effort.unwrap_or(name == OPENAI),
        free: entry.free.unwrap_or(name == OLLAMA),
        prices: entry.prices,
    })
}

fn entries(home: &Path) -> Result<BTreeMap<String, Entry>> {
    let path = home.join(FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => parse(&text).with_context(|| format!("parse {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

/// How `model` at `provider` is priced, from `home`'s config. No key is
/// needed, so a model the session used earlier can be priced too.
pub fn pricing(home: &Path, provider: &Provider, model: &str) -> Result<Pricing> {
    match provider {
        Provider::Anthropic => Ok(Pricing::Anthropic(model.to_string())),
        p => Ok(resolve(p.name(), entries(home)?.get(p.name()), None)?.pricing(model)),
    }
}

/// Reads the host's entry and key from `home`.
pub fn load(home: &Path, name: &str) -> Result<HostConfig> {
    let entries = entries(home)?;
    let key_path = home.join(format!("{name}-key"));
    let key = match std::fs::read_to_string(&key_path) {
        Ok(k) if k.trim().is_empty() => bail!("{} is empty", key_path.display()),
        Ok(k) => Some(k.trim().to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("read {}", key_path.display())),
    };
    let c = resolve(name, entries.get(name), key)?;
    if name == OPENAI && c.base_url == OPENAI_URL && c.key.is_none() {
        bail!("openai needs an API key in ~/.dizzi/{OPENAI}-key");
    }
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ollama_is_built_in_and_others_need_a_base_url() {
        let o = resolve(OLLAMA, None, None).unwrap();
        assert_eq!(o.base_url, OLLAMA_URL);
        assert!(o.free && !o.reasoning_effort && o.key.is_none());
        assert_eq!(o.pricing("qwen3:4b"), Pricing::Free);
        let e = resolve("openrouter", None, None).unwrap_err().to_string();
        assert!(
            e.contains("[openrouter]") && e.contains("providers.toml"),
            "{e}"
        );
    }

    #[test]
    fn entries_override_and_price_their_models() {
        let entries = parse(
            r#"
            [ollama]
            reasoning_effort = true
            [openrouter]
            base_url = "https://openrouter.ai/api/v1"
            [openrouter.prices."qwen/qwen3-coder"]
            input = 0.2
            output = 0.8
            "#,
        )
        .unwrap();
        let o = resolve(OLLAMA, entries.get(OLLAMA), None).unwrap();
        assert!(o.reasoning_effort && o.free);
        let r = resolve("openrouter", entries.get("openrouter"), Some("k".into())).unwrap();
        assert!(!r.free);
        assert_eq!(r.key.as_deref(), Some("k"));
        assert_eq!(
            r.pricing("qwen/qwen3-coder"),
            Pricing::PerMillion(Price {
                input: 0.2,
                output: 0.8,
                cache_read: None
            })
        );
        assert_eq!(r.pricing("other"), Pricing::Unknown);
        assert!(parse("[anthropic]\nbase_url = \"x\"").is_err());
        // OpenAI is built in and sends effort.
        let o = resolve(OPENAI, None, Some("k".into())).unwrap();
        assert!(o.base_url == OPENAI_URL && o.reasoning_effort && !o.free);
        let local = parse("[openai]\nbase_url = \"http://localhost:11434/v1\"").unwrap();
        let l = resolve(OPENAI, local.get(OPENAI), None).unwrap();
        assert_eq!(
            (l.base_url.as_str(), l.key.as_deref()),
            ("http://localhost:11434/v1", None)
        );
        assert!(parse("[x]\nbase_ur = \"typo\"").is_err());
    }

    #[test]
    fn the_key_comes_from_its_own_file() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path(), OLLAMA).unwrap().key, None);
        std::fs::write(dir.path().join("ollama-key"), "secret\n").unwrap();
        assert_eq!(
            load(dir.path(), OLLAMA).unwrap().key.as_deref(),
            Some("secret")
        );
        std::fs::write(dir.path().join("ollama-key"), " \n").unwrap();
        assert!(load(dir.path(), OLLAMA).is_err());
        // OpenAI needs a key at its own URL, but not to be priced.
        let e = load(dir.path(), OPENAI).unwrap_err().to_string();
        assert!(e.contains("openai-key"), "{e}");
        assert_eq!(
            pricing(dir.path(), &Provider::OpenAI, "gpt-x").unwrap(),
            Pricing::Unknown
        );
        assert_eq!(
            pricing(dir.path(), &Provider::Chat(OLLAMA.into()), "m").unwrap(),
            Pricing::Free
        );
        std::fs::write(dir.path().join(FILE), "not toml [").unwrap();
        assert!(load(dir.path(), OLLAMA).is_err());
    }
}
