//! What the configuration leaves off or unable to run, said once at
//! startup and again by `dizzi status`. Pure: whether a program exists is
//! the caller's question to answer.

use crate::config::{Config, FixerConfig};

/// Without `repo`, notes are kept and wait; nothing is fixed.
pub const FIXER_OFF: &str = "feedback fixer off: no `repo` in config.toml, so `fb:` notes are \
     kept and wait until `repo` names a dizzi checkout";

/// The program an agent setting runs.
pub fn program(agent: &FixerConfig) -> &str {
    match agent {
        FixerConfig::Codex { .. } => "codex",
        FixerConfig::Claude { .. } => "claude",
        FixerConfig::Command { argv } => argv.first().map(String::as_str).unwrap_or(""),
    }
}

/// One line per feature that is off, or on but missing the program it
/// runs. A missing program is not turned into "off": the feature still
/// runs and records each failure, and this says why ahead of time.
pub fn startup(cfg: &Config, on_path: impl Fn(&str) -> bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut missing = |feature: &str, prog: &str, setting: &str, effect: &str| {
        if !on_path(prog) {
            out.push(format!(
                "{feature}: `{prog}` not found on PATH; {effect} until it is installed or \
                 `{setting}` in config.toml names another agent"
            ));
        }
    };
    if cfg.repo.is_some() {
        missing(
            "feedback fixer",
            program(&cfg.fixer),
            "fixer",
            "every note's fix fails",
        );
    }
    if cfg.memory.sleep {
        missing(
            "sleep",
            program(&cfg.memory.sleeper),
            "memory.sleeper",
            "every sleep run fails",
        );
    }
    if cfg.review.enabled {
        missing(
            "review",
            program(&cfg.review.reviewer),
            "review.reviewer",
            "every review fails",
        );
    }
    if cfg.intentions.enabled && cfg.intentions.judge {
        missing(
            "intentions judge",
            program(&cfg.intentions.judge_agent),
            "intentions.judge_agent",
            "every judge run fails",
        );
    }
    if cfg.repo.is_none() {
        out.insert(0, FIXER_OFF.to_string());
    }
    if cfg.memory.sleep && !on_path("agent-inbox") {
        out.push(
            "sleep reports: `agent-inbox` not found on PATH; each run's memory diff stays in \
             the dizzi home and the run records a delivery failure"
                .into(),
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn config(toml: &str) -> Config {
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join("config.toml"), toml).unwrap();
        Config::load(home.path()).unwrap()
    }

    #[test]
    fn a_fresh_install_says_the_fixer_is_off_and_names_each_missing_program() {
        let n = startup(&config(""), |_| false);
        assert_eq!(n[0], FIXER_OFF);
        // No repo, so no fixer program is needed.
        assert!(!n.iter().any(|l| l.starts_with("feedback fixer:")), "{n:?}");
        for feature in ["sleep:", "review:", "intentions judge:", "sleep reports:"] {
            assert!(
                n.iter().any(|l| l.starts_with(feature)),
                "{feature} in {n:?}"
            );
        }
        assert!(n.iter().any(|l| l.contains("`codex` not found")), "{n:?}");
    }

    #[test]
    fn everything_present_says_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(&format!("repo = {:?}\n", dir.path().display().to_string()));
        assert!(startup(&cfg, |_| true).is_empty());
    }

    #[test]
    fn features_turned_off_need_no_program() {
        let cfg = config(
            "[memory]\nsleep = false\n[review]\nenabled = false\n[intentions]\nenabled = false\n",
        );
        assert_eq!(startup(&cfg, |_| false), vec![FIXER_OFF.to_string()]);
    }

    #[test]
    fn a_command_agent_is_checked_by_its_program() {
        let cfg =
            config("[review]\nreviewer = { kind = \"command\", argv = [\"/opt/rev\", \"-x\"] }\n");
        let n = startup(&cfg, |p| p != "/opt/rev");
        assert_eq!(n.len(), 2, "{n:?}");
        assert!(n[1].contains("`/opt/rev` not found"), "{n:?}");
    }
}
