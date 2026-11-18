//! `~/.noesis/config.toml`. Missing file means defaults; a malformed file is
//! a startup error, never silently ignored.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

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

/// Which headless coding agent runs a fix (FixerAgentAdapter).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum FixerConfig {
    Codex {
        #[serde(default)]
        model: Option<String>,
    },
    Claude {
        #[serde(default)]
        model: Option<String>,
    },
    /// Arbitrary program; receives NOESIS_BRIEF, NOESIS_RESULT, NOESIS_NOTE_ID.
    Command { argv: Vec<String> },
}

impl Default for FixerConfig {
    fn default() -> Self {
        FixerConfig::Codex { model: None }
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
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    /// The Noesis repository fixers work on.
    pub repo: PathBuf,
    pub base_branch: String,
    pub debounce_secs: u64,
    pub push: bool,
    pub draft_pr: bool,
    pub fixer_timeout_secs: u64,
    pub worktrees_dir: PathBuf,
    pub fixer: FixerConfig,
    pub prediction: PredictionConfig,
}

impl Config {
    pub fn load(home: &Path) -> Result<Config> {
        let path = home.join("config.toml");
        let raw: RawConfig = if path.exists() {
            let text =
                fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
            toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?
        } else {
            toml::from_str("").context("default config")?
        };
        let repo = match raw.repo {
            Some(r) => r,
            None => noesis_contracts::paths::user_home()?.join("projects/noesis"),
        };
        if let FixerConfig::Command { argv } = &raw.fixer {
            if argv.is_empty() {
                bail!("fixer.kind = \"command\" requires a non-empty argv");
            }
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
        })
    }

    /// Startup check: fail loudly now rather than on the first note.
    pub fn validate(&self) -> Result<()> {
        if !self.repo.join(".git").exists() {
            bail!(
                "repo {} is not a git repository (set `repo` in config.toml)",
                self.repo.display()
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_apply_without_a_file() {
        let home = tempfile::tempdir().unwrap();
        let c = Config::load(home.path()).unwrap();
        assert_eq!(c.base_branch, "main");
        assert_eq!(c.debounce_secs, 120);
        assert!(c.push && c.draft_pr);
        assert_eq!(c.fixer, FixerConfig::Codex { model: None });
        assert_eq!(c.worktrees_dir, home.path().join("worktrees"));
        assert_eq!(c.prediction, PredictionConfig::default());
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
    fn command_fixer_parses() {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("config.toml"),
            "repo = \"/r\"\ndebounce_secs = 0\n[fixer]\nkind = \"command\"\nargv = [\"/bin/fix\", \"-v\"]\n",
        )
        .unwrap();
        let c = Config::load(home.path()).unwrap();
        assert_eq!(c.repo, PathBuf::from("/r"));
        assert_eq!(c.debounce_secs, 0);
        assert_eq!(
            c.fixer,
            FixerConfig::Command {
                argv: vec!["/bin/fix".into(), "-v".into()]
            }
        );
    }
}
