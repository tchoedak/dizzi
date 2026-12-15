//! Failover (docs/failover.md): when a model's usage runs out, the session
//! goes on with the next model in `~/.dizzi/failover.toml`, if one passes
//! every check here. No file, or an empty one, means no failover: the turn
//! stops and says what ran out. The file is the consent; `/failover` edits
//! it from a session.
//!
//! ```toml
//! [[fallback]]
//! model = "openai:gpt-5.5"
//! metered = true      # may move a free session onto metered billing
//! context = 400000    # the model's window: skipped when the session holds more
//! ```
//!
//! Pure apart from `load` and `save`: what an error means
//! (`exhausted`), whose family a model is, and which fallback to take
//! (`pick`).

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::{parse_model, Provider, Settings};

pub const FILE: &str = "failover.toml";

/// A `retry-after` longer than this is not a rate limit to wait out
/// inside a request: the usage is spent for now.
pub const MAX_WAIT_SECS: u64 = 60;

/// One fallback model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    /// `provider:model`, as `/model` takes it.
    pub model: String,
    /// May move a session from free to metered billing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub metered: bool,
    /// The model's context window in tokens; skipped when the session's
    /// context is larger. Unset: not checked, and an oversized request is
    /// refused by the provider, loudly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<u64>,
}

impl Entry {
    /// As `/failover add` takes it: `provider:model [metered] [context=N]`.
    pub fn parse_args(args: &str) -> Result<Entry> {
        let mut words = args.split_whitespace();
        let Some(model) = words.next() else {
            bail!("name a model: /failover add provider:model [metered] [context=N]");
        };
        let mut e = Entry {
            model: label(model)?,
            metered: false,
            context: None,
        };
        for w in words {
            match w.split_once('=') {
                None if w == "metered" => e.metered = true,
                Some(("context", n)) => {
                    e.context = Some(
                        n.parse()
                            .ok()
                            .filter(|n| *n > 0)
                            .with_context(|| format!("context={n} is not a token count"))?,
                    )
                }
                _ => bail!("{w:?} is not `metered` or `context=N`"),
            }
        }
        Ok(e)
    }

    /// One line, as `/failover` lists it.
    pub fn describe(&self) -> String {
        let mut s = self.model.clone();
        if self.metered {
            s.push_str(" · metered");
        }
        if let Some(c) = self.context {
            s.push_str(&format!(" · context {c}"));
        }
        s
    }
}

/// `s` as a session labels its model: bare for Anthropic, else
/// `provider:model`. An error if it names no model.
fn label(s: &str) -> Result<String> {
    let (provider, model) = parse_model(s)?;
    Ok(Settings {
        provider,
        model,
        ..Settings::default()
    }
    .model_label())
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Chain {
    #[serde(default)]
    fallback: Vec<Entry>,
}

/// The chain in a file's text. Every model must parse, and none twice.
pub fn parse(text: &str) -> Result<Vec<Entry>> {
    let c: Chain = toml::from_str(text)?;
    let mut out: Vec<Entry> = Vec::new();
    for mut e in c.fallback {
        e.model = label(&e.model)?;
        if out.iter().any(|o| o.model == e.model) {
            bail!("{} is listed twice", e.model);
        }
        out.push(e);
    }
    Ok(out)
}

pub fn render(chain: &[Entry]) -> Result<String> {
    let body = toml::to_string(&Chain {
        fallback: chain.to_vec(),
    })?;
    Ok(format!(
        "# Models a session fails over to, in order, when its usage runs out\n\
         # (docs/failover.md). Written by /failover; comments are not kept.\n\n{body}"
    ))
}

pub fn path(home: &Path) -> PathBuf {
    home.join(FILE)
}

/// The chain in `home`. No file is no chain; one that does not read is an
/// error naming it, never an empty chain.
pub fn load(home: &Path) -> Result<Vec<Entry>> {
    let p = path(home);
    match std::fs::read_to_string(&p) {
        Ok(t) => parse(&t).with_context(|| format!("read {}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("read {}", p.display())),
    }
}

/// Writes the chain through a temporary file, so a reader never sees half.
pub fn save(home: &Path, chain: &[Entry]) -> Result<()> {
    write(home, &render(chain)?)
}

fn write(home: &Path, text: &str) -> Result<()> {
    let p = path(home);
    let tmp = home.join(format!("{FILE}.tmp"));
    std::fs::create_dir_all(home).with_context(|| format!("create {}", home.display()))?;
    std::fs::write(&tmp, text).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, &p).with_context(|| format!("write {}", p.display()))
}

/// One fallback as the setup wizard appends it, with comment lines above
/// it saying why it was kept (`note`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Appended {
    pub entry: Entry,
    pub note: Option<String>,
}

/// The `[[fallback]]` table for `a`, as appended and as the wizard's
/// confirm shows it.
pub fn block(a: &Appended) -> String {
    let mut s = String::new();
    if let Some(n) = &a.note {
        for l in n.lines() {
            s.push_str(&format!("# {l}\n"));
        }
    }
    s.push_str("[[fallback]]\n");
    s.push_str(&format!(
        "model = {}\n",
        toml::Value::String(a.entry.model.clone())
    ));
    if a.entry.metered {
        s.push_str("metered = true\n");
    }
    if let Some(c) = a.entry.context {
        s.push_str(&format!("context = {c}\n"));
    }
    s
}

/// The file's text with `added` appended under what is there, so its
/// comments and layout survive. `existing` is `None` when there is no
/// file. A file that does not read is an error, never replaced; so is an
/// append that would not read back as the old chain followed by `added`
/// (a model listed twice, say).
pub fn append_text(existing: Option<&str>, added: &[Appended]) -> Result<String> {
    let (old, mut text) = match existing {
        Some(t) => (parse(t)?, t.to_string()),
        None => (
            Vec::new(),
            "# Models a session fails over to, in order, when its usage runs out\n\
             # (docs/failover.md). /failover setup appends here and keeps comments;\n\
             # /failover add, remove and clear rewrite the file without them.\n"
                .to_string(),
        ),
    };
    for a in added {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&block(a));
    }
    let want: Vec<Entry> = old
        .into_iter()
        .chain(added.iter().map(|a| a.entry.clone()))
        .collect();
    let got = parse(&text).context("the appended file would not read")?;
    if got != want {
        bail!("the appended file would not read back as the chain plus what was added");
    }
    Ok(text)
}

/// Appends `added` to the chain in `home` in place (`append_text`).
/// Returns the chain as written.
pub fn append(home: &Path, added: &[Appended]) -> Result<Vec<Entry>> {
    let p = path(home);
    let existing = match std::fs::read_to_string(&p) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("read {}", p.display())),
    };
    let text =
        append_text(existing.as_deref(), added).with_context(|| format!("{}", p.display()))?;
    write(home, &text)?;
    parse(&text)
}

/// A provider said the usage is spent: credit, quota or plan limit, or a
/// wait too long to sit out. Never retried; the agent fails over on it.
#[derive(Debug)]
pub struct Exhausted {
    /// Who said so: "the Messages API", "openai".
    pub what: String,
    pub why: String,
}

impl std::fmt::Display for Exhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} says the usage is spent: {}", self.what, self.why)
    }
}

impl std::error::Error for Exhausted {}

/// Error codes and types that mean the usage is spent, wherever they come:
/// OpenAI's quota, a ChatGPT plan's limit (`responses::plan_error` says it
/// in the plan's words), Anthropic's billing error.
pub fn exhausted_code(code: &str) -> bool {
    matches!(
        code,
        "insufficient_quota" | "subscription_sharing_usage_limit_exceeded" | "billing_error"
    )
}

/// Whether an HTTP error means the usage is spent, and why. `None` is any
/// other error, retried or not as before.
pub fn exhausted(status: u16, body: &str, retry_after: Option<u64>) -> Option<String> {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let err = &v["error"];
    let message = err["message"]
        .as_str()
        .or_else(|| err.as_str())
        .unwrap_or("")
        .to_string();
    let coded = [&err["code"], &err["type"]]
        .iter()
        .filter_map(|c| c.as_str())
        .any(exhausted_code);
    let said = |fallback: String| {
        if message.is_empty() {
            fallback
        } else {
            message.clone()
        }
    };
    if coded || status == 402 {
        return Some(said(format!("HTTP {status}")));
    }
    if status == 400 && message.to_lowercase().contains("credit balance is too low") {
        return Some(message);
    }
    match retry_after {
        Some(s) if status == 429 && s > MAX_WAIT_SECS => Some(format!(
            "rate limited for {s}s{}",
            if message.is_empty() {
                String::new()
            } else {
                format!(" ({message})")
            }
        )),
        _ => None,
    }
}

/// A model family, for keeping the reviewer independent (inspiration 11.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Family {
    Anthropic,
    OpenAI,
    /// Anything else, by the model's name.
    Other(String),
}

impl std::fmt::Display for Family {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Family::Anthropic => f.write_str("Anthropic"),
            Family::OpenAI => f.write_str("OpenAI"),
            Family::Other(n) => f.write_str(n),
        }
    }
}

/// Whose model this is. Anthropic and OpenAI serve their own; a host is
/// read by the model's name (`anthropic/claude-...` at a gateway,
/// `gpt-oss` on Ollama).
pub fn family(provider: &Provider, model: &str) -> Family {
    match provider {
        Provider::Anthropic => return Family::Anthropic,
        Provider::OpenAI | Provider::ChatGPT => return Family::OpenAI,
        Provider::Chat(_) => {}
    }
    let name = model.to_lowercase();
    let base = name.rsplit('/').next().unwrap_or(&name);
    let o_series = base.starts_with('o') && base[1..].starts_with(|c: char| c.is_ascii_digit());
    if name.starts_with("anthropic/") || base.starts_with("claude") {
        Family::Anthropic
    } else if name.starts_with("openai/")
        || base.starts_with("gpt")
        || base.starts_with("codex")
        || o_series
    {
        Family::OpenAI
    } else {
        Family::Other(base.split(':').next().unwrap_or(base).to_string())
    }
}

/// How a model is paid for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Billing {
    /// A model on this machine.
    Free,
    /// The human's subscription (a ChatGPT plan), not per token.
    Plan,
    /// Per token, on a key.
    Metered,
}

impl Billing {
    fn session(self) -> &'static str {
        match self {
            Billing::Free => "free",
            Billing::Plan => "plan",
            Billing::Metered => "metered",
        }
    }
}

/// The reviewer the session's turns go to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Review {
    Off,
    Family(Family),
    /// Review is on but its family cannot be told: no fallback is taken.
    Unknown(String),
}

/// A fallback as the agent found it now.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub entry: Entry,
    pub settings: Settings,
    pub billing: Billing,
    /// Whether it can be sent to: a key, a level for the session's effort.
    pub ready: std::result::Result<(), String>,
}

/// The session at the moment its usage ran out.
#[derive(Debug, Clone, Copy)]
pub struct Now<'a> {
    pub current: &'a Settings,
    pub billing: Billing,
    pub context: u64,
    /// Models that ran out earlier this session.
    pub tried: &'a [String],
    pub review: &'a Review,
}

/// Why `c` cannot be taken now, or `None` if it can.
pub fn refusal(c: &Candidate, now: &Now) -> Option<String> {
    let label = c.settings.model_label();
    if label == now.current.model_label() {
        return Some("is the model that ran out".into());
    }
    if now.tried.contains(&label) {
        return Some("ran out earlier this session".into());
    }
    if let Err(why) = &c.ready {
        return Some(why.clone());
    }
    // Onto per-token billing from a session that was not on it is a new
    // bill: only with the human's `metered`.
    if c.billing == Billing::Metered && now.billing != Billing::Metered && !c.entry.metered {
        return Some(format!(
            "would move this {} session onto metered billing (add it with `metered` to allow)",
            now.billing.session()
        ));
    }
    match now.review {
        Review::Off => {}
        Review::Family(f) if family(&c.settings.provider, &c.settings.model) == *f => {
            return Some(format!(
                "is the reviewer's family ({f}): review would check its own family's work"
            ));
        }
        Review::Family(_) => {}
        Review::Unknown(why) => {
            return Some(format!(
                "review is on and the reviewer's family is unknown ({why})"
            ))
        }
    }
    match c.entry.context {
        Some(window) if now.context > window => Some(format!(
            "holds {window} tokens and the session has {}",
            now.context
        )),
        _ => None,
    }
}

/// The first candidate that passes, and why each one before it did not.
pub fn pick(candidates: &[Candidate], now: &Now) -> (Option<usize>, Vec<String>) {
    let mut skipped = Vec::new();
    for (i, c) in candidates.iter().enumerate() {
        match refusal(c, now) {
            None => return (Some(i), skipped),
            Some(why) => skipped.push(format!("{} {why}", c.entry.model)),
        }
    }
    (None, skipped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(m: &str) -> Entry {
        Entry::parse_args(m).unwrap()
    }

    fn candidate(m: &str, billing: Billing) -> Candidate {
        let entry = entry(m);
        let (provider, model) = parse_model(&entry.model).unwrap();
        Candidate {
            settings: Settings {
                provider,
                model,
                ..Settings::default()
            },
            entry,
            billing,
            ready: Ok(()),
        }
    }

    #[test]
    fn the_file_round_trips_and_names_models_as_a_session_does() {
        let chain = vec![
            entry("anthropic:claude-sonnet-5-5"),
            entry("openai:gpt-5.5 metered context=400000"),
        ];
        assert_eq!(chain[0].model, "claude-sonnet-5-5");
        assert_eq!(parse(&render(&chain).unwrap()).unwrap(), chain);
        assert_eq!(parse("").unwrap(), vec![]);
    }

    #[test]
    fn a_bad_file_is_an_error_never_an_empty_chain() {
        assert!(parse("[[fallback]]\nmodel = \"x\"\nmetred = true\n").is_err());
        assert!(parse("[[fallback]]\nmodel = \"openai:\"\n").is_err());
        assert!(
            parse("[[fallback]]\nmodel = \"a\"\n[[fallback]]\nmodel = \"anthropic:a\"\n")
                .unwrap_err()
                .to_string()
                .contains("twice")
        );
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()).unwrap(), vec![]);
        std::fs::write(path(dir.path()), "fallback = 3").unwrap();
        assert!(format!("{:#}", load(dir.path()).unwrap_err()).contains(FILE));
        save(dir.path(), &[entry("ollama:qwen3")]).unwrap();
        assert_eq!(load(dir.path()).unwrap(), vec![entry("ollama:qwen3")]);
    }

    #[test]
    fn append_keeps_the_file_and_adds_under_it() {
        let a = |m: &str, note: Option<&str>| Appended {
            entry: entry(m),
            note: note.map(String::from),
        };
        // No file: a header, then the blocks.
        let t = append_text(None, &[a("openai:gpt-5.5 metered context=400000", None)]).unwrap();
        assert!(t.starts_with("# Models a session fails over to"), "{t}");
        assert_eq!(
            parse(&t).unwrap(),
            vec![entry("openai:gpt-5.5 metered context=400000")]
        );
        // A hand-written file keeps its comments; the note goes above.
        let hand = "# mine\n[[fallback]]\nmodel = \"ollama:qwen3\" # local";
        let t = append_text(Some(hand), &[a("claude-sonnet-5-5", Some("kept: why"))]).unwrap();
        assert!(t.starts_with(hand), "{t}");
        assert!(t.contains("\n\n# kept: why\n[[fallback]]\nmodel = \"claude-sonnet-5-5\"\n"));
        assert_eq!(
            parse(&t).unwrap(),
            vec![entry("ollama:qwen3"), entry("claude-sonnet-5-5")]
        );
        // A file that does not read is never replaced; nor is a duplicate added.
        assert!(append_text(Some("fallback = 3"), &[a("ollama:x", None)]).is_err());
        assert!(append_text(Some(hand), &[a("ollama:qwen3", None)])
            .unwrap_err()
            .to_string()
            .contains("would not read"));
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(path(dir.path()), "fallback = 3").unwrap();
        assert!(append(dir.path(), &[a("ollama:x", None)]).is_err());
        assert_eq!(
            std::fs::read_to_string(path(dir.path())).unwrap(),
            "fallback = 3"
        );
        std::fs::remove_file(path(dir.path())).unwrap();
        let chain = append(dir.path(), &[a("ollama:x", None), a("ollama:y", None)]).unwrap();
        assert_eq!(chain, vec![entry("ollama:x"), entry("ollama:y")]);
        assert_eq!(load(dir.path()).unwrap(), chain);
    }

    #[test]
    fn add_arguments_are_a_model_then_flags() {
        assert!(Entry::parse_args("").is_err());
        assert!(Entry::parse_args("openai:x cheap").is_err());
        assert!(Entry::parse_args("openai:x context=0").is_err());
        assert!(Entry::parse_args("openai:x context=lots").is_err());
        let e = Entry::parse_args("openai:x metered context=1000").unwrap();
        assert_eq!(e.describe(), "openai:x · metered · context 1000");
    }

    #[test]
    fn spent_usage_is_told_from_a_rate_limit() {
        let body = |code: &str, msg: &str| {
            serde_json::json!({"error": {"code": code, "type": code, "message": msg}}).to_string()
        };
        // OpenAI's quota comes as a 429, which was retried as a rate limit.
        assert_eq!(
            exhausted(
                429,
                &body("insufficient_quota", "You exceeded your current quota"),
                None
            )
            .as_deref(),
            Some("You exceeded your current quota")
        );
        assert!(exhausted(
            429,
            &body("subscription_sharing_usage_limit_exceeded", ""),
            None
        )
        .is_some());
        assert!(exhausted(402, "", None).is_some());
        let anthropic =
            serde_json::json!({"type": "error", "error": {"type": "invalid_request_error",
            "message": "Your credit balance is too low to access the Anthropic API."}})
            .to_string();
        assert!(exhausted(400, &anthropic, None).is_some());
        assert!(exhausted(400, &body("invalid_request_error", "bad"), None).is_none());
        // A short wait is a rate limit; a long one is spent usage.
        let limited = body("rate_limit_error", "slow down");
        assert_eq!(exhausted(429, &limited, Some(30)), None);
        assert_eq!(exhausted(429, &limited, None), None);
        assert_eq!(
            exhausted(429, &limited, Some(3600)).as_deref(),
            Some("rate limited for 3600s (slow down)")
        );
        assert_eq!(exhausted(503, "", Some(3600)), None);
    }

    #[test]
    fn families_follow_the_provider_or_the_models_name() {
        let chat = Provider::Chat("openrouter".into());
        assert_eq!(family(&Provider::Anthropic, "x"), Family::Anthropic);
        assert_eq!(family(&Provider::OpenAI, "x"), Family::OpenAI);
        assert_eq!(family(&Provider::ChatGPT, "x"), Family::OpenAI);
        assert_eq!(
            family(&chat, "anthropic/claude-sonnet-5"),
            Family::Anthropic
        );
        assert_eq!(family(&chat, "openai/gpt-5"), Family::OpenAI);
        assert_eq!(family(&chat, "gpt-oss:20b"), Family::OpenAI);
        assert_eq!(family(&chat, "o4-mini"), Family::OpenAI);
        assert_eq!(family(&chat, "olmo-2"), Family::Other("olmo-2".into()));
        assert_eq!(family(&chat, "qwen3:4b"), Family::Other("qwen3".into()));
        assert_eq!(
            family(&chat, "qwen/qwen3-coder"),
            Family::Other("qwen3-coder".into())
        );
    }

    #[test]
    fn pick_takes_the_first_fallback_that_passes_every_check_and_says_why_not_the_others() {
        let current = Settings {
            provider: Provider::Chat("ollama".into()),
            model: "qwen3".into(),
            ..Settings::default()
        };
        let tried = vec!["openai:gpt-a".to_string()];
        let review = Review::Family(Family::Anthropic);
        let now = Now {
            current: &current,
            billing: Billing::Free,
            context: 50_000,
            tried: &tried,
            review: &review,
        };
        let mut no_key = candidate("openai:gpt-b", Billing::Metered);
        no_key.ready = Err("no key".into());
        let cands = vec![
            candidate("ollama:qwen3", Billing::Free),
            candidate("openai:gpt-a metered", Billing::Metered),
            no_key,
            candidate("openai:gpt-c", Billing::Metered),
            candidate("claude-sonnet-5-5 metered", Billing::Metered),
            candidate("ollama:small context=32000", Billing::Free),
            candidate("ollama:big context=128000", Billing::Free),
        ];
        let (i, skipped) = pick(&cands, &now);
        assert_eq!(i, Some(6));
        let why = skipped.join("\n");
        for part in [
            "ollama:qwen3 is the model that ran out",
            "openai:gpt-a ran out earlier",
            "openai:gpt-b no key",
            "openai:gpt-c would move this free session onto metered billing",
            "claude-sonnet-5-5 is the reviewer's family (Anthropic)",
            "ollama:small holds 32000 tokens and the session has 50000",
        ] {
            assert!(why.contains(part), "{part:?} not in\n{why}");
        }
        let unknown = Review::Unknown("a command reviewer".into());
        let (i, skipped) = pick(
            &cands[6..],
            &Now {
                review: &unknown,
                ..now
            },
        );
        assert_eq!(i, None);
        assert!(skipped[0].contains("reviewer's family is unknown (a command reviewer)"));
        // Off: the family is no reason.
        let (i, _) = pick(
            &cands[4..5],
            &Now {
                review: &Review::Off,
                ..now
            },
        );
        assert_eq!(i, Some(0));
        // A plan session onto a key needs `metered`; onto another free or
        // plan model, or from a metered session, it does not.
        let plan = Now {
            billing: Billing::Plan,
            review: &Review::Off,
            ..now
        };
        let (i, skipped) = pick(&cands[3..4], &plan);
        assert_eq!(i, None);
        assert!(
            skipped[0].contains("move this plan session onto metered"),
            "{skipped:?}"
        );
        assert_eq!(pick(&cands[6..7], &plan).0, Some(0));
        let metered = Now {
            billing: Billing::Metered,
            ..plan
        };
        assert_eq!(pick(&cands[3..4], &metered).0, Some(0));
    }
}
