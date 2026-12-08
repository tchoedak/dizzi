//! `~/.dizzi/config.toml`. Missing file means defaults; a malformed file is
//! a startup error, never silently ignored.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use dizzi_review::Severity;
use serde::Deserialize;

/// The review hook waits 600s for dizzid; a review must end before that,
/// leaving time to answer.
pub const MAX_REVIEW_SECS: u64 = 540;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    repo: Option<PathBuf>,
    #[serde(default = "default_base_branch")]
    base_branch: String,
    #[serde(default = "default_debounce_secs")]
    debounce_secs: u64,
    #[serde(default = "default_true")]
    push: bool,
    #[serde(default = "default_true")]
    draft_pr: bool,
    #[serde(default = "default_fixer_timeout_secs")]
    fixer_timeout_secs: u64,
    worktrees_dir: Option<PathBuf>,
    #[serde(default)]
    fixer: FixerConfig,
    #[serde(default)]
    prediction: PredictionConfig,
    #[serde(default)]
    memory: MemoryConfig,
    #[serde(default)]
    review: ReviewConfig,
    #[serde(default)]
    intentions: IntentionsConfig,
}

fn default_base_branch() -> String {
    "main".to_string()
}
fn default_debounce_secs() -> u64 {
    120
}
fn default_true() -> bool {
    true
}
fn default_fixer_timeout_secs() -> u64 {
    1800
}

/// Which headless coding agent runs a fix, a review, sleep or the judge
/// (FixerAgentAdapter).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum FixerConfig {
    /// The default: Codex if `codex` is on PATH, else Claude Code if
    /// `claude` is, else dizzi's own agent. Resolved once at startup.
    #[default]
    Auto,
    Codex {
        #[serde(default)]
        model: Option<String>,
    },
    Claude {
        #[serde(default)]
        model: Option<String>,
    },
    /// Dizzi's own agent loop (`dizzi run -p`), with the binary dizzid runs
    /// from: needs a model provider and no other agent.
    Dizzi {
        #[serde(default)]
        model: Option<String>,
    },
    /// Arbitrary program; receives DIZZI_BRIEF, DIZZI_RESULT, DIZZI_NOTE_ID.
    Command { argv: Vec<String> },
}

impl FixerConfig {
    /// `Auto` as the agent it picks, given which programs are on PATH; any
    /// other setting as it is.
    pub fn resolve(&self, on_path: impl Fn(&str) -> bool) -> FixerConfig {
        match self {
            FixerConfig::Auto if on_path("codex") => FixerConfig::Codex { model: None },
            FixerConfig::Auto if on_path("claude") => FixerConfig::Claude { model: None },
            FixerConfig::Auto => FixerConfig::Dizzi { model: None },
            other => other.clone(),
        }
    }
}

/// Build item 1 mechanisms, each an ablation flag (inspiration 15).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PredictionConfig {
    /// Record tool calls as episodes. Everything below needs it.
    pub episodes: bool,
    /// Ask for `predict:` lines at session start and score them (2.1, 2.2).
    pub predictions: bool,
    /// Tell the model when a prediction was wrong (2.3).
    pub surprise_context: bool,
    /// Mismatches in a row on one command class before investigation mode
    /// (2.5); 0 disables.
    pub investigate_after: u32,
    /// Block `Stop` after unverified code edits (2.6).
    pub evidence_gate: bool,
    /// Count working-tree changes as edits, however they were made
    /// (`sed -i`, scripts), using a git fingerprint after each tool call.
    pub tree_changes: bool,
    /// Judge a check by its output when a pipe or a later command sets the
    /// shell line's exit status (`cargo test | tail`); `Unknown` when the
    /// output says neither. Off: the exit status is trusted as before.
    pub masked_checks: bool,
}

impl Default for PredictionConfig {
    fn default() -> Self {
        Self {
            episodes: true,
            predictions: true,
            surprise_context: true,
            investigate_after: 3,
            evidence_gate: true,
            tree_changes: true,
            masked_checks: true,
        }
    }
}

/// Build item 2 mechanisms, each an ablation flag (inspiration 15).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MemoryConfig {
    /// Attach memories to the tool calls that walk into their place (4.1).
    pub surface: bool,
    /// Check a memory's verifier before surfacing it; a failure marks it
    /// stale (3.6).
    pub verify_on_recall: bool,
    /// Share of selected memories withheld, to measure whether surfacing
    /// helps (memory.md section 6). 0 shows everything.
    pub withhold_rate: f64,
    /// Memories surfaced (or withheld) per tool call.
    pub max_per_call: u32,
    /// Characters of memory text per session, both arms counted.
    pub max_chars_per_session: u32,
    /// Form memories offline from recent sessions (3.2).
    pub sleep: bool,
    /// Sleep only after this long with no tool calls.
    pub sleep_idle_minutes: u32,
    /// And at most once in this many hours.
    pub sleep_every_hours: u32,
    /// Limit for one repo's model step.
    pub sleep_timeout_secs: u64,
    /// New memories one run may write per repo.
    pub max_new_per_repo: u32,
    /// Which headless agent proposes memories (read-only).
    pub sleeper: FixerConfig,
    /// Downscaling (3.3): each sleep multiplies the weight of every memory
    /// in a repo worked in since the last sleep by this (squared without a
    /// verifier). 1.0 turns it off.
    pub decay: f64,
    /// Ask the sleeper to judge shown surfacings and revise its own
    /// memories (slice 3).
    pub judge: bool,
    /// Run due verifiers during sleep, spacing passes out (4.4).
    pub spaced_verification: bool,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            surface: true,
            verify_on_recall: true,
            withhold_rate: 0.3,
            max_per_call: 2,
            max_chars_per_session: 2000,
            sleep: true,
            sleep_idle_minutes: 30,
            sleep_every_hours: 20,
            sleep_timeout_secs: 900,
            max_new_per_repo: 5,
            sleeper: FixerConfig::default(),
            decay: 0.85,
            judge: true,
            spaced_verification: true,
        }
    }
}

/// Build item 5 (review.md section 5), each an ablation flag
/// (inspiration 15).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReviewConfig {
    /// Review turns that edited code with a second model (11.1).
    pub enabled: bool,
    /// Share of eligible turns in the withheld arm. 0 reviews all.
    pub withhold_rate: f64,
    /// Still review withheld turns, recording findings without waking.
    pub shadow: bool,
    /// The least severe finding that wakes the session: `P0` to `P3`.
    pub wake_at: String,
    pub timeout_secs: u64,
    /// Reviews started per day (UTC), both arms counted.
    pub daily_limit: u32,
    /// Which headless agent reviews (read-only).
    pub reviewer: FixerConfig,
}

impl Default for ReviewConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            withhold_rate: 0.5,
            shadow: true,
            wake_at: "P1".into(),
            timeout_secs: 420,
            daily_limit: 30,
            reviewer: FixerConfig::default(),
        }
    }
}

impl ReviewConfig {
    /// `wake_at` as a severity; `load` has checked it.
    pub fn wake_severity(&self) -> Severity {
        Severity::parse(&self.wake_at).unwrap_or(Severity::P1)
    }
}

/// Build item 6 (intentions.md), each an ablation flag (inspiration 15).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IntentionsConfig {
    /// Fire intentions on their cues (5.1, 5.2).
    pub enabled: bool,
    /// Ask the agent for `later:` lines and read them at `Stop`.
    pub capture: bool,
    /// Share of agent-written intentions withheld; the human's never are.
    pub withhold_rate: f64,
    /// Firings before an unclosed intention expires.
    pub max_fires: u32,
    /// Intentions fired at one session start.
    pub max_per_session: u32,
    /// Judge whether fired intentions were done, on both arms (section 7).
    pub judge: bool,
    /// The judge runs only after this long with no tool calls...
    pub judge_idle_minutes: u32,
    /// ...and at most once in this many hours.
    pub judge_every_hours: u32,
    /// Limit for one repo's judge run.
    pub judge_timeout_secs: u64,
    /// Which headless agent judges (read-only).
    pub judge_agent: FixerConfig,
}

impl Default for IntentionsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            capture: true,
            withhold_rate: 0.3,
            max_fires: 3,
            max_per_session: 5,
            judge: true,
            judge_idle_minutes: 30,
            judge_every_hours: 20,
            judge_timeout_secs: 600,
            judge_agent: FixerConfig::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    /// The dizzi checkout fixers work on. None turns the feedback fixer
    /// off: notes are kept and wait.
    pub repo: Option<PathBuf>,
    pub base_branch: String,
    pub debounce_secs: u64,
    pub push: bool,
    pub draft_pr: bool,
    pub fixer_timeout_secs: u64,
    pub worktrees_dir: PathBuf,
    pub fixer: FixerConfig,
    pub prediction: PredictionConfig,
    pub memory: MemoryConfig,
    pub review: ReviewConfig,
    pub intentions: IntentionsConfig,
}

impl Config {
    /// Every `auto` agent setting as the agent it picks (`FixerConfig::resolve`).
    pub fn resolve_agents(&mut self, on_path: impl Fn(&str) -> bool) {
        for a in [
            &mut self.fixer,
            &mut self.memory.sleeper,
            &mut self.review.reviewer,
            &mut self.intentions.judge_agent,
        ] {
            *a = a.resolve(&on_path);
        }
    }

    pub fn load(home: &Path) -> Result<Config> {
        let path = home.join("config.toml");
        let raw: RawConfig = if path.exists() {
            let text =
                fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
            toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?
        } else {
            toml::from_str("").context("default config")?
        };
        let repo = raw.repo;
        if let FixerConfig::Command { argv } = &raw.fixer {
            if argv.is_empty() {
                bail!("fixer.kind = \"command\" requires a non-empty argv");
            }
        }
        if let FixerConfig::Command { argv } = &raw.memory.sleeper {
            if argv.is_empty() {
                bail!("memory.sleeper.kind = \"command\" requires a non-empty argv");
            }
        }
        if !(0.0..=1.0).contains(&raw.memory.withhold_rate) {
            bail!(
                "memory.withhold_rate must be between 0 and 1, got {}",
                raw.memory.withhold_rate
            );
        }
        if !(raw.memory.decay > 0.0 && raw.memory.decay <= 1.0) {
            bail!(
                "memory.decay must be above 0 and at most 1 (1 turns decay off), got {}",
                raw.memory.decay
            );
        }
        if let FixerConfig::Command { argv } = &raw.review.reviewer {
            if argv.is_empty() {
                bail!("review.reviewer.kind = \"command\" requires a non-empty argv");
            }
        }
        if !(0.0..=1.0).contains(&raw.review.withhold_rate) {
            bail!(
                "review.withhold_rate must be between 0 and 1, got {}",
                raw.review.withhold_rate
            );
        }
        if Severity::parse(&raw.review.wake_at).is_none() {
            bail!(
                "review.wake_at must be P0, P1, P2 or P3, got {:?}",
                raw.review.wake_at
            );
        }
        if raw.review.timeout_secs == 0 || raw.review.timeout_secs > MAX_REVIEW_SECS {
            bail!(
                "review.timeout_secs must be 1 to {MAX_REVIEW_SECS} (the hook waits 600s), got {}",
                raw.review.timeout_secs
            );
        }
        if !(0.0..=1.0).contains(&raw.intentions.withhold_rate) {
            bail!(
                "intentions.withhold_rate must be between 0 and 1, got {}",
                raw.intentions.withhold_rate
            );
        }
        if let FixerConfig::Command { argv } = &raw.intentions.judge_agent {
            if argv.is_empty() {
                bail!("intentions.judge_agent.kind = \"command\" requires a non-empty argv");
            }
        }
        if raw.intentions.max_fires == 0 || raw.intentions.max_per_session == 0 {
            bail!("intentions.max_fires and intentions.max_per_session must be at least 1");
        }
        Ok(Config {
            repo,
            base_branch: raw.base_branch,
            debounce_secs: raw.debounce_secs,
            push: raw.push,
            draft_pr: raw.draft_pr,
            fixer_timeout_secs: raw.fixer_timeout_secs,
            worktrees_dir: raw.worktrees_dir.unwrap_or_else(|| home.join("worktrees")),
            fixer: raw.fixer,
            prediction: raw.prediction,
            memory: raw.memory,
            review: raw.review,
            intentions: raw.intentions,
        })
    }

    /// Startup check: fail loudly now rather than on the first note.
    pub fn validate(&self) -> Result<()> {
        if let Some(repo) = &self.repo {
            if !repo.join(".git").exists() {
                bail!(
                    "repo {} is not a git repository (fix `repo` in config.toml, or remove it to turn the feedback fixer off)",
                    repo.display()
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_agents_can_be_dizzi_or_auto() {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("config.toml"),
            "[fixer]\nkind = \"dizzi\"\nmodel = \"openai:gpt-x\"\n\
             [review.reviewer]\nkind = \"auto\"\n\
             [memory.sleeper]\nkind = \"dizzi\"\n",
        )
        .unwrap();
        let c = Config::load(home.path()).unwrap();
        assert_eq!(
            c.fixer,
            FixerConfig::Dizzi {
                model: Some("openai:gpt-x".into())
            }
        );
        assert_eq!(c.review.reviewer, FixerConfig::Auto);
        assert_eq!(c.memory.sleeper, FixerConfig::Dizzi { model: None });
    }

    #[test]
    fn auto_prefers_codex_then_claude_then_dizzi() {
        let has = |names: &'static [&'static str]| move |p: &str| names.contains(&p);
        let auto = FixerConfig::Auto;
        assert_eq!(
            auto.resolve(has(&["codex", "claude"])),
            FixerConfig::Codex { model: None }
        );
        assert_eq!(
            auto.resolve(has(&["claude"])),
            FixerConfig::Claude { model: None }
        );
        assert_eq!(auto.resolve(has(&[])), FixerConfig::Dizzi { model: None });
        let set = FixerConfig::Claude {
            model: Some("m".into()),
        };
        assert_eq!(set.resolve(has(&[])), set, "a named agent is kept");

        let home = tempfile::tempdir().unwrap();
        let mut c = Config::load(home.path()).unwrap();
        c.resolve_agents(has(&[]));
        for a in [
            &c.fixer,
            &c.memory.sleeper,
            &c.review.reviewer,
            &c.intentions.judge_agent,
        ] {
            assert_eq!(a, &FixerConfig::Dizzi { model: None });
        }
    }

    #[test]
    fn defaults_apply_without_a_file() {
        let home = tempfile::tempdir().unwrap();
        let c = Config::load(home.path()).unwrap();
        assert_eq!(c.base_branch, "main");
        assert_eq!(c.debounce_secs, 120);
        assert!(c.push && c.draft_pr);
        assert_eq!(c.fixer, FixerConfig::Auto);
        assert_eq!(c.worktrees_dir, home.path().join("worktrees"));
        assert_eq!(c.prediction, PredictionConfig::default());
        assert_eq!(c.memory, MemoryConfig::default());
        assert_eq!(c.review, ReviewConfig::default());
        assert_eq!(c.intentions, IntentionsConfig::default());
    }

    #[test]
    fn intention_flags_parse_and_are_checked() {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("config.toml"),
            "[intentions]\ncapture = false\nmax_fires = 1\n",
        )
        .unwrap();
        let i = Config::load(home.path()).unwrap().intentions;
        assert!(!i.capture && i.enabled);
        assert_eq!(i.max_fires, 1);
        for bad in [
            "withhold_rate = 1.1",
            "max_fires = 0",
            "max_per_session = 0",
            "fire = true",
        ] {
            fs::write(
                home.path().join("config.toml"),
                format!("[intentions]\n{bad}\n"),
            )
            .unwrap();
            assert!(Config::load(home.path()).is_err(), "{bad}");
        }
    }

    #[test]
    fn review_flags_parse_and_are_checked() {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("config.toml"),
            "[review]\nwithhold_rate = 0.0\nwake_at = \"P0\"\n[review.reviewer]\nkind = \"claude\"\n",
        )
        .unwrap();
        let r = Config::load(home.path()).unwrap().review;
        assert_eq!(r.withhold_rate, 0.0);
        assert_eq!(r.wake_severity(), Severity::P0);
        assert_eq!(r.reviewer, FixerConfig::Claude { model: None });
        assert!(r.enabled && r.shadow);
        for bad in [
            "withhold_rate = 2.0",
            "wake_at = \"high\"",
            "timeout_secs = 0",
            "timeout_secs = 900",
            "enable = false",
            "[review.reviewer]\nkind = \"command\"\nargv = []",
        ] {
            fs::write(
                home.path().join("config.toml"),
                format!("[review]\n{bad}\n"),
            )
            .unwrap();
            assert!(Config::load(home.path()).is_err(), "{bad}");
        }
    }

    #[test]
    fn memory_flags_parse_and_the_rate_is_bounded() {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("config.toml"),
            "[memory]\nwithhold_rate = 0.0\nmax_per_call = 1\n",
        )
        .unwrap();
        let m = Config::load(home.path()).unwrap().memory;
        assert_eq!(m.withhold_rate, 0.0);
        assert_eq!(m.max_per_call, 1);
        assert!(m.surface && m.verify_on_recall);
        fs::write(
            home.path().join("config.toml"),
            "[memory]\nsleep = false\n[memory.sleeper]\nkind = \"claude\"\n",
        )
        .unwrap();
        let m = Config::load(home.path()).unwrap().memory;
        assert!(!m.sleep);
        assert_eq!(m.sleeper, FixerConfig::Claude { model: None });
        for bad in [
            "withhold_rate = 1.5",
            "withhold_rate = -0.1",
            "decay = 0.0",
            "decay = 1.2",
            "surfaces = false",
            "[memory.sleeper]\nkind = \"command\"\nargv = []",
        ] {
            fs::write(
                home.path().join("config.toml"),
                format!("[memory]\n{bad}\n"),
            )
            .unwrap();
            assert!(Config::load(home.path()).is_err(), "{bad}");
        }
    }

    #[test]
    fn prediction_flags_parse_and_reject_typos() {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("config.toml"),
            "[prediction]\nevidence_gate = false\ninvestigate_after = 0\n",
        )
        .unwrap();
        let p = Config::load(home.path()).unwrap().prediction;
        assert!(!p.evidence_gate && p.episodes && p.predictions);
        assert_eq!(p.investigate_after, 0);
        fs::write(
            home.path().join("config.toml"),
            "[prediction]\nevidence_gates = false\n",
        )
        .unwrap();
        assert!(Config::load(home.path()).is_err());
    }

    #[test]
    fn unknown_keys_and_empty_command_are_errors() {
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join("config.toml"), "pussh = false\n").unwrap();
        assert!(Config::load(home.path()).is_err());
        fs::write(
            home.path().join("config.toml"),
            "[fixer]\nkind = \"command\"\nargv = []\n",
        )
        .unwrap();
        assert!(Config::load(home.path()).is_err());
    }

    #[test]
    fn no_repo_is_valid_and_a_repo_that_is_not_git_is_not() {
        let home = tempfile::tempdir().unwrap();
        let c = Config::load(home.path()).unwrap();
        assert_eq!(c.repo, None);
        c.validate().unwrap();

        let not_git = home.path().join("plain");
        fs::create_dir(&not_git).unwrap();
        fs::write(
            home.path().join("config.toml"),
            format!("repo = {:?}\n", not_git.display().to_string()),
        )
        .unwrap();
        let err = Config::load(home.path()).unwrap().validate().unwrap_err();
        assert!(err.to_string().contains("is not a git repository"), "{err}");

        fs::create_dir(not_git.join(".git")).unwrap();
        Config::load(home.path()).unwrap().validate().unwrap();
    }

    #[test]
    fn command_fixer_parses() {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("config.toml"),
            "repo = \"/r\"\ndebounce_secs = 0\n[fixer]\nkind = \"command\"\nargv = [\"/bin/fix\", \"-v\"]\n",
        )
        .unwrap();
        let c = Config::load(home.path()).unwrap();
        assert_eq!(c.repo, Some(PathBuf::from("/r")));
        assert_eq!(c.debounce_secs, 0);
        assert_eq!(
            c.fixer,
            FixerConfig::Command {
                argv: vec!["/bin/fix".into(), "-v".into()]
            }
        );
    }
}
