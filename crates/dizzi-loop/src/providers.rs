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

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::api::{Price, Pricing, Provider};
use crate::setup::{Found, Removal, Table, Target, ANTHROPIC};

pub const FILE: &str = "providers.toml";
pub const OLLAMA: &str = "ollama";
const OLLAMA_URL: &str = "http://localhost:11434/v1";
pub const OPENAI: &str = "openai";
const OPENAI_URL: &str = "https://api.openai.com/v1";

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub base_url: Option<String>,
    pub reasoning_effort: Option<bool>,
    /// Forward `xhigh` and `max` reasoning levels too. Off by default:
    /// gateways refuse them.
    pub effort_above_high: Option<bool>,
    /// The host is on this machine, so its models are free. Defaults to true
    /// for `ollama` at a loopback URL. Ollama's cloud models (a `cloud` or
    /// `-cloud` tag) are never free: ollama.com bills them per token.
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
    /// Forward `xhigh` and `max` too, which OpenAI-shaped gateways refuse
    /// but Ollama cloud forwards. Off by default, so a gateway keeps its
    /// fail-fast refusal instead of a 400 mid-run.
    pub effort_above_high: bool,
    pub free: bool,
    pub prices: BTreeMap<String, Price>,
}

impl HostConfig {
    pub fn pricing(&self, model: &str) -> Pricing {
        if self.free && !ollama_cloud(model) {
            return Pricing::Free;
        }
        self.prices
            .get(model)
            .map_or(Pricing::Unknown, |p| Pricing::PerMillion(*p))
    }
}

/// An Ollama model that a local daemon forwards to ollama.com: its tag is
/// `cloud` (`gemma4:cloud`) or ends in `-cloud` (`gpt-oss:120b-cloud`).
fn ollama_cloud(model: &str) -> bool {
    model
        .rsplit_once(':')
        .is_some_and(|(_, tag)| tag == "cloud" || tag.ends_with("-cloud"))
}

/// Whether `url` points at this machine.
fn loopback(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split('/').next().unwrap_or("");
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => authority.split(':').next().unwrap_or(""),
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

pub fn parse(text: &str) -> Result<BTreeMap<String, Entry>> {
    let entries: BTreeMap<String, Entry> = toml::from_str(text)?;
    for name in entries.keys() {
        match name.parse::<Provider>()? {
            Provider::Chat(_) | Provider::OpenAI => {}
            Provider::Anthropic => {
                bail!("[{name}] is not configured here: the Anthropic key is ANTHROPIC_API_KEY or ~/.dizzi/anthropic-key")
            }
            Provider::ChatGPT => {
                bail!("[{name}] is not configured here: sign in with `dizzi providers` (ChatGPT plan)")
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
    let free = entry.free.unwrap_or(name == OLLAMA && loopback(&base_url));
    Ok(HostConfig {
        base_url,
        key,
        reasoning_effort: entry.reasoning_effort.unwrap_or(name == OPENAI),
        effort_above_high: entry.effort_above_high.unwrap_or(false),
        free,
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
        Provider::ChatGPT => Ok(Pricing::Plan),
        p => Ok(resolve(p.name(), entries(home)?.get(p.name()), None)?.pricing(model)),
    }
}

/// Reads the host's entry and key from `home`.
pub fn load(home: &Path, name: &str) -> Result<HostConfig> {
    let entries = entries(home)?;
    let key = read_key(home, name)?;
    let c = resolve(name, entries.get(name), key)?;
    if name == OPENAI && c.base_url == OPENAI_URL && c.key.is_none() {
        bail!("openai needs an API key in ~/.dizzi/{OPENAI}-key: `dizzi providers` sets one up");
    }
    Ok(c)
}

pub fn key_path(home: &Path, name: &str) -> PathBuf {
    home.join(format!("{name}-key"))
}

/// `name`'s key file: none where there is no file; an empty one is an
/// error, not a missing key.
pub fn read_key(home: &Path, name: &str) -> Result<Option<String>> {
    let key_path = key_path(home, name);
    match std::fs::read_to_string(&key_path) {
        Ok(k) if k.trim().is_empty() => bail!("{} is empty", key_path.display()),
        Ok(k) => Ok(Some(k.trim().to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", key_path.display())),
    }
}

/// What is set up: the Anthropic key in the environment (`anthropic_env`,
/// read by the caller), the key files for Anthropic, OpenAI and each host
/// with a table, and the tables. A config that does not read is an error,
/// never "nothing set up".
pub fn found(home: &Path, anthropic_env: bool) -> Result<Found> {
    let entries = entries(home)?;
    let mut keys = BTreeSet::new();
    let names = [ANTHROPIC, OPENAI]
        .into_iter()
        .map(String::from)
        .chain(entries.keys().cloned());
    for name in names {
        if key_path(home, &name)
            .try_exists()
            .with_context(|| format!("look for {}", key_path(home, &name).display()))?
        {
            keys.insert(name);
        }
    }
    let chatgpt = crate::chatgpt::load(home)?.map(|c| crate::setup::ChatGpt {
        ready: c.refresh_token.is_some() && c.plan_granted(),
        email: c.email,
    });
    Ok(Found {
        anthropic_env,
        keys,
        entries,
        chatgpt,
    })
}

/// Writes `text` to `path`, readable only by its owner, replacing the file
/// in one step so a crash never leaves half of it.
pub(crate) fn write_private(path: &Path, text: &str) -> Result<()> {
    let dir = path.parent().context("a file in a directory")?;
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let name = path.file_name().context("a file name")?.to_string_lossy();
    let tmp = dir.join(format!(".{name}.{}", std::process::id()));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("write {}", tmp.display()))?;
    f.write_all(text.as_bytes())
        .and_then(|()| f.sync_all())
        .with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replace {}", path.display()))
}

/// Saves `name`'s key (checked by `setup::check_key`) to its key file.
pub fn save_key(home: &Path, name: &str, key: &str) -> Result<PathBuf> {
    let key = crate::setup::check_key(key)?;
    let p = key_path(home, name);
    write_private(&p, &format!("{key}\n"))?;
    Ok(p)
}

fn config_text(home: &Path) -> Result<String> {
    let path = home.join(FILE);
    match std::fs::read_to_string(&path) {
        Ok(t) => Ok(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

/// Sets `name`'s table in `providers.toml`, keeping the rest of the file.
pub fn save_table(home: &Path, name: &str, t: &Table) -> Result<()> {
    let text = crate::setup::with_table(&config_text(home)?, name, t)?;
    write_private(&home.join(FILE), &text)
}

/// Deletes what `r` names for `name`. A file already gone is not an error:
/// what was asked for is true.
pub fn remove(home: &Path, name: &str, r: &Removal) -> Result<()> {
    if name == crate::chatgpt_name() {
        // Signing out revokes the token; deleting the file would not.
        return match crate::chatgpt::sign_out(home)? {
            None => Ok(()),
            Some(note) => bail!("{note}"),
        };
    }
    if r.table {
        let text = crate::setup::without_table(&config_text(home)?, name)?;
        write_private(&home.join(FILE), &text)?;
    }
    if r.key_file {
        let p = key_path(home, name);
        match std::fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("delete {}", p.display())),
        }
    }
    Ok(())
}

/// How long a model list may take. A local server answers at once; a
/// remote one in well under this.
const PROBE_CONNECT: Duration = Duration::from_secs(5);
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// `t`'s models, listed with `key`. The error is the sentence to show the
/// human: the provider's own words where it answered.
pub fn list_models(t: &Target, key: Option<&str>) -> std::result::Result<Vec<String>, String> {
    let p = crate::setup::probe(t, key);
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(PROBE_CONNECT)
        .timeout(PROBE_TIMEOUT)
        .build();
    let mut req = agent.get(&p.url);
    for (k, v) in &p.headers {
        req = req.set(k, v);
    }
    let body = match req.call() {
        Ok(r) => r
            .into_string()
            .map_err(|e| format!("{} sent an answer that did not read: {e}", t.host()))?,
        Err(ureq::Error::Status(code, r)) => {
            let text = r.into_string().unwrap_or_default();
            return Err(crate::setup::refusal(
                t,
                code,
                &crate::http::error_message(&text),
            ));
        }
        Err(ureq::Error::Transport(e)) => {
            return Err(match e.kind() {
                // The raw BadHeader error includes the credential.
                ureq::ErrorKind::BadHeader => format!("invalid request header for {}", t.host()),
                ureq::ErrorKind::ConnectionFailed => crate::setup::unreachable(t),
                _ => format!("could not reach {}: {e}", t.host()),
            });
        }
    };
    let models = crate::setup::models(&body)
        .map_err(|e| format!("{} sent no model list: {e:#}", t.host()))?;
    if models.is_empty() {
        return Err(crate::setup::no_models(t));
    }
    Ok(models)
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
    fn ollama_cloud_models_are_never_priced_as_free() {
        // Ollama's local daemon forwards `:cloud` and `<size>-cloud` tags to
        // ollama.com, which bills by the token.
        let o = resolve(OLLAMA, None, None).unwrap();
        for m in ["glm-5.3-flash:cloud", "gpt-oss:120b-cloud"] {
            assert_eq!(o.pricing(m), Pricing::Unknown, "{m}");
        }
        for m in ["qwen3:4b", "llama3", "cloudy:7b", "cloud"] {
            assert_eq!(o.pricing(m), Pricing::Free, "{m}");
        }
        let entries = parse(
            r#"
            [ollama]
            free = true
            [ollama.prices."glm-5.3-flash:cloud"]
            input = 0.5
            output = 2.0
            "#,
        )
        .unwrap();
        let o = resolve(OLLAMA, entries.get(OLLAMA), None).unwrap();
        assert_eq!(
            o.pricing("glm-5.3-flash:cloud"),
            Pricing::PerMillion(Price {
                input: 0.5,
                output: 2.0,
                cache_read: None
            })
        );
        // `free = true` means this machine; it does not make a cloud model free.
        assert_eq!(o.pricing("gpt-oss:120b-cloud"), Pricing::Unknown);
        assert_eq!(o.pricing("qwen3:4b"), Pricing::Free);
    }

    #[test]
    fn ollama_off_this_machine_is_not_free_by_default() {
        // ollama.com's own API names cloud models without the suffix.
        let at = |url: &str| {
            let e = Entry {
                base_url: Some(url.into()),
                ..Entry::default()
            };
            resolve(OLLAMA, Some(&e), None).unwrap()
        };
        assert_eq!(
            at("https://ollama.com/v1").pricing("gpt-oss:120b"),
            Pricing::Unknown
        );
        assert_eq!(
            at("http://gpu-box.lan:11434/v1").pricing("qwen3:4b"),
            Pricing::Unknown
        );
        for url in [
            "http://localhost:11434/v1",
            "http://127.0.0.1:11434/v1/",
            "http://[::1]:11434/v1",
        ] {
            assert_eq!(at(url).pricing("qwen3:4b"), Pricing::Free, "{url}");
        }
        // Said outright, it holds: the human knows the box is theirs.
        let e = Entry {
            base_url: Some("http://gpu-box.lan:11434/v1".into()),
            free: Some(true),
            ..Entry::default()
        };
        let o = resolve(OLLAMA, Some(&e), None).unwrap();
        assert_eq!(o.pricing("qwen3:4b"), Pricing::Free);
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
        assert!(parse("[chatgpt]\nbase_url = \"x\"").is_err());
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
    fn keys_and_tables_are_saved_private_and_load_back_and_removal_takes_both() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        assert!(found(&home, false).unwrap().nothing_set_up());
        let key = format!("k-{}", 42);
        let p = save_key(&home, "openrouter", &format!(" {key}\n")).unwrap();
        assert_eq!(p, home.join("openrouter-key"));
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(save_key(&home, "openrouter", "a b").is_err());
        std::fs::write(home.join(FILE), "# kept\n").unwrap();
        let t = Table {
            base_url: "https://openrouter.ai/api/v1".into(),
            free: false,
        };
        save_table(&home, "openrouter", &t).unwrap();
        let text = std::fs::read_to_string(home.join(FILE)).unwrap();
        assert!(text.starts_with("# kept\n"), "{text}");
        let c = load(&home, "openrouter").unwrap();
        assert_eq!(c.key.as_deref(), Some(key.as_str()));
        assert_eq!(c.base_url, "https://openrouter.ai/api/v1");
        let f = found(&home, false).unwrap();
        assert!(!f.nothing_set_up());
        assert!(f.keys.contains("openrouter"));
        remove(
            &home,
            "openrouter",
            &Removal {
                key_file: true,
                table: true,
            },
        )
        .unwrap();
        assert!(!home.join("openrouter-key").exists());
        assert!(found(&home, false).unwrap().nothing_set_up());
        // Removing what is already gone is done, not an error.
        remove(
            &home,
            "openrouter",
            &Removal {
                key_file: true,
                table: true,
            },
        )
        .unwrap();
        std::fs::write(home.join(FILE), "broken [").unwrap();
        assert!(found(&home, false).is_err(), "a broken config is no answer");
    }

    /// A server that answers every request with `status` and `body`, and
    /// records each request's head.
    fn serve(status: u16, body: &'static str) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut head = String::new();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    head.push_str(&line);
                }
                tx.send(head).unwrap();
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        (url, rx)
    }

    #[test]
    fn model_listing_never_echoes_a_malformed_header() {
        let key = format!("private{}\nvalue", std::process::id());
        let t = Target::custom("h", "http://127.0.0.1:1/v1");
        let error = list_models(&t, Some(&key)).unwrap_err();
        assert_eq!(error, "invalid request header for 127.0.0.1:1");
    }

    #[test]
    fn the_model_list_checks_the_key_and_says_why_it_failed() {
        let (url, seen) = serve(200, r#"{"data": [{"id": "m1"}, {"id": "m2"}]}"#);
        let t = Target::custom("h", &url);
        let key = format!("k{}", 7);
        assert_eq!(list_models(&t, Some(&key)).unwrap(), ["m1", "m2"]);
        let head = seen.recv().unwrap();
        assert!(head.starts_with("GET /v1/models "), "{head}");
        assert!(
            head.to_lowercase()
                .contains(&format!("authorization: bearer {key}")),
            "{head}"
        );
        let (url, _seen) = serve(401, r#"{"error": {"message": "invalid key"}}"#);
        let e = list_models(&Target::custom("h", &url), Some(&key)).unwrap_err();
        assert!(e.ends_with("refused the key: 401 invalid key"), "{e}");
        let (url, _seen) = serve(200, r#"{"object": "list", "data": null}"#);
        let mut ollama = Target::ollama();
        ollama.base_url = url;
        assert!(list_models(&ollama, None)
            .unwrap_err()
            .contains("ollama pull"));
        // A port nothing listens on. Not a freed ephemeral port: tests
        // running in parallel bind ephemeral ports for their own servers and
        // can take it before this connects. Port 1 is privileged and never
        // handed out by a bind to port 0.
        let url = "http://127.0.0.1:1/v1";
        let e = list_models(&Target::custom("h", url), None).unwrap_err();
        assert!(e.starts_with("nothing answers at 127.0.0.1:"), "{e}");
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
            pricing(dir.path(), &Provider::ChatGPT, "gpt-x").unwrap(),
            Pricing::Plan
        );
        assert_eq!(
            pricing(dir.path(), &Provider::OpenAI, "gpt-x").unwrap(),
            Pricing::Unknown
        );
        assert_eq!(
            pricing(dir.path(), &Provider::Chat(OLLAMA.into()), "m").unwrap(),
            Pricing::Free
        );
        assert_eq!(
            pricing(dir.path(), &Provider::Chat(OLLAMA.into()), "m:cloud").unwrap(),
            Pricing::Unknown
        );
        std::fs::write(dir.path().join(FILE), "not toml [").unwrap();
        assert!(load(dir.path(), OLLAMA).is_err());
    }
}
