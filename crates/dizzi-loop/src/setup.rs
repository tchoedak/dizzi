//! Guided provider setup's rules (docs/agent-loop.md, "Setting up a
//! provider"): the providers the guide offers, the request that checks a
//! key, what a model list means, the `providers.toml` edit a host needs,
//! and what counts as set up. Pure; the IO is in `providers.rs`.
//!
//! A key is checked by listing the provider's models, which spends no
//! tokens, and is saved only after that passes.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;

use crate::api::Provider;
use crate::providers::{self, Entry, OLLAMA, OPENAI};

pub const ANTHROPIC: &str = "anthropic";
pub const ANTHROPIC_URL: &str = "https://api.anthropic.com";
const OPENAI_URL: &str = "https://api.openai.com/v1";
const OLLAMA_URL: &str = "http://localhost:11434/v1";

/// Which API a provider speaks, which decides how its models are listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Api {
    Anthropic,
    Responses,
    Chat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyNeed {
    Required,
    /// A host that may or may not take one: an empty key is no key.
    Optional,
    /// A server on this machine.
    None,
    /// No key: the human signs in through the browser (ChatGPT plan).
    SignIn,
}

/// A host's table in `providers.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    pub base_url: String,
    pub free: bool,
}

/// A provider the guide sets up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// The provider's name, as `--model name:model` takes it.
    pub name: String,
    pub label: String,
    pub api: Api,
    /// Anthropic's API root, or a host's `/v1`.
    pub base_url: String,
    pub key: KeyNeed,
    /// Where a key is made.
    pub key_page: Option<&'static str>,
    /// What to write to `providers.toml`; none for a provider built in.
    pub table: Option<Table>,
}

impl Target {
    pub fn anthropic(base_url: &str) -> Target {
        Target {
            name: ANTHROPIC.into(),
            label: "Anthropic".into(),
            api: Api::Anthropic,
            base_url: base_url.trim_end_matches('/').into(),
            key: KeyNeed::Required,
            key_page: Some("platform.claude.com/settings/keys"),
            table: None,
        }
    }

    pub fn openai() -> Target {
        Target {
            name: OPENAI.into(),
            label: "OpenAI".into(),
            api: Api::Responses,
            base_url: OPENAI_URL.into(),
            key: KeyNeed::Required,
            key_page: Some("platform.openai.com/api-keys"),
            table: None,
        }
    }

    /// OpenAI on the human's ChatGPT plan, signed in through the browser.
    pub fn chatgpt() -> Target {
        Target {
            name: crate::chatgpt_name().into(),
            label: "ChatGPT plan".into(),
            api: Api::Responses,
            base_url: crate::chatgpt::RESOURCE.into(),
            key: KeyNeed::SignIn,
            key_page: None,
            table: None,
        }
    }

    pub fn ollama() -> Target {
        Target {
            name: OLLAMA.into(),
            label: "Ollama".into(),
            api: Api::Chat,
            base_url: OLLAMA_URL.into(),
            key: KeyNeed::None,
            key_page: None,
            table: None,
        }
    }

    /// A host the human names, at a URL already checked.
    pub fn custom(name: &str, base_url: &str) -> Target {
        Target {
            name: name.into(),
            label: name.into(),
            api: Api::Chat,
            base_url: base_url.into(),
            key: KeyNeed::Optional,
            key_page: None,
            table: Some(Table {
                base_url: base_url.into(),
                free: false,
            }),
        }
    }

    /// Where the guide's lines say the server is: its host and port.
    pub fn host(&self) -> String {
        host_of(&self.base_url)
    }
}

/// A Chat Completions host the guide knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preset {
    pub name: &'static str,
    pub label: &'static str,
    pub base_url: &'static str,
    pub key_page: Option<&'static str>,
    /// A server on this machine: no key, every model free.
    pub local: bool,
}

pub const HOSTS: [Preset; 4] = [
    Preset {
        name: "openrouter",
        label: "OpenRouter",
        base_url: "https://openrouter.ai/api/v1",
        key_page: Some("openrouter.ai/settings/keys"),
        local: false,
    },
    Preset {
        name: "groq",
        label: "Groq",
        base_url: "https://api.groq.com/openai/v1",
        key_page: Some("console.groq.com/keys"),
        local: false,
    },
    Preset {
        name: "together",
        label: "Together",
        base_url: "https://api.together.xyz/v1",
        key_page: None,
        local: false,
    },
    Preset {
        name: "lmstudio",
        label: "LM Studio",
        base_url: "http://localhost:1234/v1",
        key_page: None,
        local: true,
    },
];

impl Preset {
    pub fn target(&self) -> Target {
        Target {
            name: self.name.into(),
            label: self.label.into(),
            api: Api::Chat,
            base_url: self.base_url.into(),
            key: if self.local {
                KeyNeed::None
            } else {
                KeyNeed::Required
            },
            key_page: self.key_page,
            table: Some(Table {
                base_url: self.base_url.into(),
                free: self.local,
            }),
        }
    }
}

/// A name for a host the human adds: a provider name dizzi does not build
/// in, since it names the host's table and key file.
pub fn check_name(name: &str) -> Result<String> {
    let name = name.trim();
    match name.parse::<Provider>()? {
        Provider::Chat(n) if n == OLLAMA => bail!("ollama is built in; pick it from the list"),
        Provider::Chat(n) => Ok(n),
        _ => bail!("{name} is built in; pick it from the list"),
    }
}

/// A host's base URL: http or https with a host, without a trailing `/`.
pub fn check_url(url: &str) -> Result<String> {
    let url = url.trim().trim_end_matches('/');
    let parsed = url::Url::parse(url).with_context(|| format!("{url:?} is not a URL"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        bail!("{url:?} is not an http or https URL");
    }
    Ok(url.to_string())
}

/// A pasted key, without the spaces and newline around it. A key with
/// spaces inside is a paste that caught something else.
pub fn check_key(key: &str) -> Result<String> {
    let key = key.trim();
    if key.is_empty() {
        bail!("the key is empty");
    }
    if key.chars().any(char::is_whitespace) {
        bail!("a key has no spaces in it; paste just the key");
    }
    Ok(key.to_string())
}

/// The request that lists a provider's models.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
}

pub fn probe(t: &Target, key: Option<&str>) -> Probe {
    match t.api {
        Api::Anthropic => Probe {
            url: format!("{}/v1/models?limit=1000", t.base_url),
            headers: key
                .map(|k| ("x-api-key", k.to_string()))
                .into_iter()
                .chain([(
                    "anthropic-version",
                    crate::anthropic::API_VERSION.to_string(),
                )])
                .collect(),
        },
        Api::Responses | Api::Chat => Probe {
            url: format!("{}/models", t.base_url),
            headers: key
                .map(|k| ("authorization", format!("Bearer {k}")))
                .into_iter()
                .collect(),
        },
    }
}

/// The model ids in a model list (`{"data": [{"id": ...}]}`, which all
/// these APIs send), newest first where every entry says when it was made.
pub fn models(body: &str) -> Result<Vec<String>> {
    let v: Value = serde_json::from_str(body).context("the answer is not JSON")?;
    // A ChatGPT plan's catalog: `models[]` by `slug`, in the server's
    // order, those meant to be shown.
    if let Some(Value::Array(m)) = v.get("models") {
        return m
            .iter()
            .filter(|m| m["visibility"] == "list")
            .map(|m| {
                m["slug"]
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| anyhow!("a model in the list has no slug"))
            })
            .collect();
    }
    let data = match v.get("data") {
        Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(a)) => a,
        _ => bail!("the answer has no model list"),
    };
    let mut listed: Vec<(Option<i64>, String)> = data
        .iter()
        .map(|m| {
            let id = m["id"]
                .as_str()
                .ok_or_else(|| anyhow!("a model in the list has no id"))?;
            Ok((m["created"].as_i64(), id.to_string()))
        })
        .collect::<Result<_>>()?;
    if listed.iter().all(|(c, _)| c.is_some()) {
        listed.sort_by_key(|m| std::cmp::Reverse(m.0));
    }
    Ok(listed.into_iter().map(|(_, id)| id).collect())
}

/// `host:port` of a URL, or the URL itself where it does not parse.
pub fn host_of(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(u) => match (u.host_str(), u.port()) {
            (Some(h), Some(p)) => format!("{h}:{p}"),
            (Some(h), None) => h.to_string(),
            _ => url.to_string(),
        },
        Err(_) => url.to_string(),
    }
}

/// What to tell the human when the model list was refused.
pub fn refusal(t: &Target, status: u16, message: &str) -> String {
    let host = t.host();
    match status {
        401 | 403 => format!("{host} refused the key: {status} {message}"),
        404 => format!(
            "{host} has no model list at {}/models (404): is the base URL right?",
            t.base_url
        ),
        _ => format!("{host} returned {status}: {message}"),
    }
}

/// What to tell the human when nothing answered.
pub fn unreachable(t: &Target) -> String {
    format!("nothing answers at {}", t.host())
}

/// How to bring up a server on this machine that did not answer.
pub fn start_hint(t: &Target) -> Option<&'static str> {
    match t.name.as_str() {
        OLLAMA => Some("start it with `ollama serve` or the Ollama app"),
        "lmstudio" => Some("start LM Studio's server (Developer tab, or `lms server start`)"),
        _ => None,
    }
}

/// What to tell the human when the list came back empty.
pub fn no_models(t: &Target) -> String {
    match t.name.as_str() {
        OLLAMA => "Ollama has no models yet: pull one with `ollama pull qwen3:4b`".into(),
        "lmstudio" => "LM Studio has no model loaded: load one in the app".into(),
        _ => format!("{} lists no models", t.host()),
    }
}

/// `text` (a `providers.toml`) with `name`'s table set to `t`: its
/// `base_url` replaced, `free` set where `t` is free, every other line
/// (prices, comments, other hosts) kept. A new table goes at the end, so
/// the file's own comments stay where they were.
pub fn with_table(text: &str, name: &str, t: &Table) -> Result<String> {
    let mut doc: toml_edit::DocumentMut = text.parse().context("parse providers.toml")?;
    let out = if doc.contains_key(name) {
        let table = doc[name]
            .as_table_like_mut()
            .ok_or_else(|| anyhow!("[{name}] in providers.toml is not a table"))?;
        table.insert("base_url", toml_edit::value(t.base_url.as_str()));
        if t.free {
            table.insert("free", toml_edit::value(true));
        }
        doc.to_string()
    } else {
        let mut new = toml_edit::DocumentMut::new();
        let mut table = toml_edit::Table::new();
        table.insert("base_url", toml_edit::value(t.base_url.as_str()));
        if t.free {
            table.insert("free", toml_edit::value(true));
        }
        new.insert(name, toml_edit::Item::Table(table));
        let sep = match text.trim_end() {
            "" => "",
            _ if text.ends_with("\n\n") => "",
            _ if text.ends_with('\n') => "\n",
            _ => "\n\n",
        };
        format!("{text}{sep}{new}")
    };
    providers::parse(&out).context("the edited providers.toml")?;
    Ok(out)
}

/// `text` without `name`'s table.
pub fn without_table(text: &str, name: &str) -> Result<String> {
    let mut doc: toml_edit::DocumentMut = text.parse().context("parse providers.toml")?;
    doc.remove(name);
    Ok(doc.to_string())
}

/// What is on disk and in the environment, read by `providers::found`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Found {
    /// `ANTHROPIC_API_KEY` is set and not empty.
    pub anthropic_env: bool,
    /// The providers with a key file: anthropic, openai, and the hosts
    /// with a table.
    pub keys: BTreeSet<String>,
    /// `providers.toml`'s tables.
    pub entries: BTreeMap<String, Entry>,
    /// The ChatGPT sign-in, if there is one.
    pub chatgpt: Option<ChatGpt>,
}

/// What `chatgpt.rs` has saved, as `/providers` shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatGpt {
    pub email: Option<String>,
    /// Signed in now (not signed out), with plan use granted.
    pub ready: bool,
}

impl Found {
    /// Nothing is set up: no Anthropic key, no OpenAI key, no host. Ollama
    /// is built in but does not count until it has a table.
    pub fn nothing_set_up(&self) -> bool {
        !self.anthropic_env
            && !self.keys.contains(ANTHROPIC)
            && !self.keys.contains(OPENAI)
            && !self.chatgpt.as_ref().is_some_and(|c| c.ready)
            && self.entries.is_empty()
    }
}

/// What removing a provider deletes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Removal {
    pub key_file: bool,
    pub table: bool,
}

/// A provider as `/providers` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Configured {
    pub target: Target,
    /// Set up by the human; Ollama is listed without a table, and counts
    /// only when it answers.
    pub set_up: bool,
    /// Where its key or address comes from, as shown.
    pub source: String,
    /// The key the check sends comes from `ANTHROPIC_API_KEY`, which a
    /// saved file does not override.
    pub env_key: bool,
    /// None for what dizzi cannot remove (a key in the environment, Ollama
    /// built in).
    pub removal: Option<Removal>,
}

/// Every provider `/providers` lists, set up or not: Anthropic, OpenAI,
/// Ollama, then the hosts in `providers.toml` by name. `home` is how the
/// key files' directory is shown.
pub fn configured(f: &Found, anthropic_url: &str, home: &str) -> Result<Vec<Configured>> {
    let key_file = |name: &str| format!("key {home}/{name}-key");
    let mut out = Vec::new();
    let has_key = |n: &str| f.keys.contains(n);
    out.push(Configured {
        target: Target::anthropic(anthropic_url),
        set_up: f.anthropic_env || has_key(ANTHROPIC),
        source: if f.anthropic_env {
            "key from ANTHROPIC_API_KEY".into()
        } else if has_key(ANTHROPIC) {
            key_file(ANTHROPIC)
        } else {
            "not set up".into()
        },
        env_key: f.anthropic_env,
        removal: (!f.anthropic_env && has_key(ANTHROPIC)).then_some(Removal {
            key_file: true,
            table: false,
        }),
    });
    let mut openai = Target::openai();
    let openai_entry = f.entries.get(OPENAI);
    if let Some(u) = openai_entry.and_then(|e| e.base_url.clone()) {
        openai.base_url = u.trim_end_matches('/').into();
        openai.key = KeyNeed::Optional;
    }
    let openai_set_up = has_key(OPENAI) || openai_entry.is_some();
    out.push(Configured {
        source: match (has_key(OPENAI), openai_entry.is_some()) {
            (true, _) => key_file(OPENAI),
            (false, true) => format!("api at {}", openai.host()),
            (false, false) => "not set up".into(),
        },
        target: openai,
        set_up: openai_set_up,
        env_key: false,
        removal: openai_set_up.then_some(Removal {
            key_file: has_key(OPENAI),
            table: openai_entry.is_some(),
        }),
    });
    let gpt = f.chatgpt.clone().unwrap_or_default();
    out.push(Configured {
        target: Target::chatgpt(),
        set_up: gpt.ready,
        source: match (&gpt.email, gpt.ready, f.chatgpt.is_some()) {
            (Some(e), true, _) => format!("signed in as {e}"),
            (None, true, _) => "signed in".into(),
            (_, false, true) => "signed out, or plan use not allowed".into(),
            (_, false, false) => "not signed in".into(),
        },
        env_key: false,
        // Removing signs out (the token is revoked); the registration stays.
        removal: gpt.ready.then_some(Removal {
            key_file: true,
            table: false,
        }),
    });
    let mut ollama = Target::ollama();
    let ollama_entry = f.entries.get(OLLAMA);
    if let Some(u) = ollama_entry.and_then(|e| e.base_url.clone()) {
        ollama.base_url = u.trim_end_matches('/').into();
    }
    out.push(Configured {
        source: ollama.host(),
        target: ollama,
        set_up: ollama_entry.is_some(),
        env_key: false,
        removal: ollama_entry.map(|_| Removal {
            key_file: has_key(OLLAMA),
            table: true,
        }),
    });
    for (name, entry) in &f.entries {
        if name == OPENAI || name == OLLAMA {
            continue;
        }
        let c = providers::resolve(name, Some(entry), None)?;
        let preset = HOSTS.iter().find(|p| p.name == name);
        let mut target = match preset {
            Some(p) => p.target(),
            None => Target::custom(name, &c.base_url),
        };
        target.base_url = c.base_url.trim_end_matches('/').into();
        target.table = Some(Table {
            base_url: target.base_url.clone(),
            free: c.free,
        });
        if target.key == KeyNeed::Required && !preset.is_some_and(|p| !p.local) {
            target.key = KeyNeed::Optional;
        }
        let mut source = target.host();
        if has_key(name) {
            source.push_str(&format!(" · {}", key_file(name)));
        }
        out.push(Configured {
            target,
            set_up: true,
            source,
            env_key: false,
            removal: Some(Removal {
                key_file: has_key(name),
                table: true,
            }),
        });
    }
    Ok(out)
}

/// The model to put the cursor on: the one in use if listed, else dizzi's
/// default, else the newest.
pub fn preferred(models: &[String], current: Option<&str>) -> usize {
    [current, Some(crate::api::DEFAULT_MODEL)]
        .into_iter()
        .flatten()
        .find_map(|want| models.iter().position(|m| m == want))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_urls_are_checked_before_they_name_files() {
        assert_eq!(check_name(" my-host ").unwrap(), "my-host");
        for bad in ["../x", "My Host", "", "a/b"] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
        for built_in in ["anthropic", "openai", "ollama"] {
            let e = check_name(built_in).unwrap_err().to_string();
            assert!(e.contains("built in"), "{e}");
        }
        assert_eq!(
            check_url(" http://localhost:8000/v1/ ").unwrap(),
            "http://localhost:8000/v1"
        );
        assert!(check_url("localhost:8000").is_err());
        assert!(check_url("ftp://x/v1").is_err());
        assert!(check_url("not a url").is_err());
    }

    #[test]
    fn a_key_is_trimmed_and_a_paste_with_spaces_inside_is_refused() {
        let k = format!("abc{}", "123");
        assert_eq!(check_key(&format!("  {k}\n")).unwrap(), k);
        assert!(check_key(" \n").is_err());
        assert!(check_key("abc def").is_err());
    }

    #[test]
    fn the_probe_lists_models_with_each_apis_key_header() {
        let key = format!("k{}", 1);
        let a = probe(&Target::anthropic("https://api.anthropic.com/"), Some(&key));
        assert_eq!(a.url, "https://api.anthropic.com/v1/models?limit=1000");
        assert!(a.headers.contains(&("x-api-key", key.clone())));
        assert!(a.headers.iter().any(|(h, _)| *h == "anthropic-version"));
        let o = probe(&Target::openai(), Some(&key));
        assert_eq!(o.url, "https://api.openai.com/v1/models");
        assert_eq!(o.headers, [("authorization", format!("Bearer {key}"))]);
        let l = probe(&Target::ollama(), None);
        assert_eq!(l.url, "http://localhost:11434/v1/models");
        assert!(l.headers.is_empty());
    }

    #[test]
    fn a_model_list_is_newest_first_when_every_entry_is_dated() {
        let dated = r#"{"data": [{"id": "old", "created": 1}, {"id": "new", "created": 9}]}"#;
        assert_eq!(models(dated).unwrap(), ["new", "old"]);
        // Anthropic's list is already newest first and dated by string.
        let listed = r#"{"data": [{"id": "b", "created_at": "2026"}, {"id": "a"}]}"#;
        assert_eq!(models(listed).unwrap(), ["b", "a"]);
        // Ollama with nothing pulled sends null.
        assert!(models(r#"{"object": "list", "data": null}"#)
            .unwrap()
            .is_empty());
        assert!(models("<html>").is_err());
        assert!(models(r#"{"data": [{"name": "x"}]}"#).is_err());
        assert!(models(r#"{"error": "x"}"#).is_err());
    }

    #[test]
    fn refusals_say_whose_and_what_to_check() {
        let t = Target::anthropic(ANTHROPIC_URL);
        assert_eq!(
            refusal(&t, 401, "invalid x-api-key"),
            "api.anthropic.com refused the key: 401 invalid x-api-key"
        );
        let c = Target::custom("vllm", "http://localhost:8000");
        let e = refusal(&c, 404, "Not Found");
        assert!(
            e.contains("localhost:8000") && e.contains("base URL"),
            "{e}"
        );
        assert_eq!(
            refusal(&c, 500, "boom"),
            "localhost:8000 returned 500: boom"
        );
        assert_eq!(
            unreachable(&Target::ollama()),
            "nothing answers at localhost:11434"
        );
        assert!(start_hint(&Target::ollama()).is_some());
        assert!(start_hint(&t).is_none());
        assert!(no_models(&Target::ollama()).contains("ollama pull"));
    }

    #[test]
    fn a_host_table_is_added_or_updated_and_the_rest_of_the_file_is_kept() {
        let text = "# my hosts\n[openrouter]\nbase_url = \"https://old/v1\"\n[openrouter.prices.\"m\"]\ninput = 1.0\noutput = 2.0\n";
        let t = Table {
            base_url: "https://openrouter.ai/api/v1".into(),
            free: false,
        };
        let out = with_table(text, "openrouter", &t).unwrap();
        assert!(out.starts_with("# my hosts\n"), "{out}");
        let e = providers::parse(&out).unwrap();
        assert_eq!(
            e["openrouter"].base_url.as_deref(),
            Some("https://openrouter.ai/api/v1")
        );
        assert!(e["openrouter"].prices.contains_key("m"));
        let local = Table {
            base_url: "http://localhost:1234/v1".into(),
            free: true,
        };
        let out = with_table(&out, "lmstudio", &local).unwrap();
        let e = providers::parse(&out).unwrap();
        assert_eq!(e["lmstudio"].free, Some(true));
        assert_eq!(e.len(), 2);
        let out = without_table(&out, "openrouter").unwrap();
        let e = providers::parse(&out).unwrap();
        assert_eq!(e.keys().collect::<Vec<_>>(), ["lmstudio"]);
        assert!(with_table("[x\n", "y", &local).is_err());
        assert!(with_table("openrouter = 1\n", "openrouter", &local).is_err());
    }

    fn found(env: bool, keys: &[&str], toml: &str) -> Found {
        Found {
            anthropic_env: env,
            keys: keys.iter().map(|k| k.to_string()).collect(),
            entries: providers::parse(toml).unwrap(),
            chatgpt: None,
        }
    }

    #[test]
    fn chatgpt_is_listed_by_its_sign_in_and_counts_once_ready() {
        let mut f = found(false, &[], "");
        let row = |f: &Found| {
            configured(f, ANTHROPIC_URL, "~/.dizzi")
                .unwrap()
                .into_iter()
                .find(|c| c.target.name == "chatgpt")
                .unwrap()
        };
        let c = row(&f);
        assert_eq!((c.set_up, c.source.as_str()), (false, "not signed in"));
        assert_eq!((c.target.key, c.removal), (KeyNeed::SignIn, None));
        f.chatgpt = Some(ChatGpt {
            email: Some("a@example.com".into()),
            ready: true,
        });
        assert!(!f.nothing_set_up());
        let c = row(&f);
        assert_eq!(
            (c.set_up, c.source.as_str()),
            (true, "signed in as a@example.com")
        );
        assert!(c.removal.is_some(), "signing out is offered");
        f.chatgpt = Some(ChatGpt::default());
        assert!(f.nothing_set_up(), "signed out is not set up");
        assert_eq!(row(&f).source, "signed out, or plan use not allowed");
    }

    #[test]
    fn a_plan_catalog_lists_its_shown_slugs_in_the_servers_order() {
        let body = r#"{"models": [{"slug": "b", "visibility": "list"},
            {"slug": "hidden", "visibility": "hide"}, {"slug": "a", "visibility": "list"}]}"#;
        assert_eq!(models(body).unwrap(), ["b", "a"]);
        assert!(models(r#"{"models": [{"visibility": "list"}]}"#).is_err());
    }

    #[test]
    fn nothing_is_set_up_without_a_key_or_a_host_and_ollama_alone_does_not_count() {
        assert!(found(false, &[], "").nothing_set_up());
        assert!(!found(true, &[], "").nothing_set_up());
        assert!(!found(false, &["anthropic"], "").nothing_set_up());
        assert!(!found(false, &["openai"], "").nothing_set_up());
        assert!(!found(false, &[], "[ollama]\nreasoning_effort = true").nothing_set_up());
        assert!(!found(false, &[], "[x]\nbase_url = \"http://h/v1\"").nothing_set_up());
    }

    #[test]
    fn the_list_names_each_providers_source_and_what_removing_it_deletes() {
        let f = found(
            true,
            &["anthropic", "openrouter"],
            "[openrouter]\nbase_url = \"https://openrouter.ai/api/v1\"\n[vllm]\nbase_url = \"http://localhost:8000/v1\"",
        );
        let c = configured(&f, ANTHROPIC_URL, "~/.dizzi").unwrap();
        let names: Vec<&str> = c.iter().map(|c| c.target.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "anthropic",
                "openai",
                "chatgpt",
                "ollama",
                "openrouter",
                "vllm"
            ]
        );
        // The key in the environment wins and cannot be removed here.
        assert!(c[0].set_up && c[0].env_key && c[0].removal.is_none());
        assert_eq!(c[0].source, "key from ANTHROPIC_API_KEY");
        assert!(!c[1].set_up && c[1].removal.is_none());
        assert!(!c[3].set_up && c[3].removal.is_none());
        assert_eq!(c[4].source, "openrouter.ai · key ~/.dizzi/openrouter-key");
        assert_eq!(c[4].target.key, KeyNeed::Required);
        assert_eq!(
            c[4].removal,
            Some(Removal {
                key_file: true,
                table: true
            })
        );
        assert_eq!(c[5].target.key, KeyNeed::Optional);
        assert_eq!(c[5].target.base_url, "http://localhost:8000/v1");
        let f = found(
            false,
            &["anthropic"],
            "[openai]\nbase_url = \"http://localhost:11434/v1\"",
        );
        let c = configured(&f, ANTHROPIC_URL, "~/.dizzi").unwrap();
        assert_eq!(c[0].source, "key ~/.dizzi/anthropic-key");
        assert!(c[0].removal.is_some());
        assert_eq!(c[1].source, "api at localhost:11434");
        assert_eq!(c[1].target.key, KeyNeed::Optional);
    }

    #[test]
    fn the_cursor_starts_on_the_model_in_use_else_the_default() {
        let m: Vec<String> = ["a", crate::api::DEFAULT_MODEL, "c"]
            .map(String::from)
            .to_vec();
        assert_eq!(preferred(&m, Some("c")), 2);
        assert_eq!(preferred(&m, Some("gone")), 1);
        assert_eq!(preferred(&m[2..], None), 0);
    }
}
