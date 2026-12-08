//! What the configuration leaves off or unable to run, said once at
//! startup and again by `dizzi status`. Pure: whether a program exists is
//! the caller's question to answer.

use crate::config::{Config, FixerConfig};

/// Without `repo`, notes are kept and wait; nothing is fixed.
pub const FIXER_OFF: &str = "feedback fixer off: no `repo` in config.toml, so `fb:` notes are \
     kept and wait until `repo` names a dizzi checkout";

/// The program an agent setting runs from PATH; None for dizzi's own agent
/// (the running binary) and for `auto`, which is resolved first.
pub fn program(agent: &FixerConfig) -> Option<&str> {
    match agent {
        FixerConfig::Codex { .. } => Some("codex"),
        FixerConfig::Claude { .. } => Some("claude"),
        FixerConfig::Command { argv } => Some(argv.first().map(String::as_str).unwrap_or("")),
        FixerConfig::Dizzi { .. } | FixerConfig::Auto => None,
    }
}

/// One line per feature that is off, on but missing the program it runs,
/// or on an agent `auto` picked other than Codex. Takes the settings before
/// `Config::resolve_agents`. A missing program is not turned into "off":
/// the feature still runs and records each failure, and this says why
/// ahead of time.
pub fn startup(cfg: &Config, on_path: impl Fn(&str) -> bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut missing = |feature: &str, agent: &FixerConfig, setting: &str, effect: &str| {
        let resolved = agent.resolve(&on_path);
        if *agent == FixerConfig::Auto {
            match resolved {
                FixerConfig::Claude { .. } => out.push(format!(
                    "{feature}: `codex` not found on PATH; runs with `claude` (`{setting}` in \
                     config.toml picks the agent)"
                )),
                FixerConfig::Dizzi { .. } => out.push(format!(
                    "{feature}: neither `codex` nor `claude` is on PATH; runs with dizzi's own \
                     agent (`dizzi run`), which needs a model provider (`dizzi providers`)"
                )),
                _ => {}
            }
        }
        if let Some(prog) = program(&resolved) {
            if !on_path(prog) {
                out.push(format!(
                    "{feature}: `{prog}` not found on PATH; {effect} until it is installed or \
                     `{setting}` in config.toml names another agent"
                ));
            }
        }
    };
    if cfg.repo.is_some() {
        missing(
            "feedback fixer",
            &cfg.fixer,
            "fixer",
            "every note's fix fails",
        );
    }
    if cfg.memory.sleep {
        missing(
            "sleep",
            &cfg.memory.sleeper,
            "memory.sleeper",
            "every sleep run fails",
        );
    }
    if cfg.review.enabled {
        missing(
            "review",
            &cfg.review.reviewer,
            "review.reviewer",
            "every review fails",
        );
    }
    if cfg.intentions.enabled && cfg.intentions.judge {
        missing(
            "intentions judge",
            &cfg.intentions.judge_agent,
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
    fn a_fresh_install_without_codex_or_claude_runs_dizzis_own_agent() {
        let n = startup(&config(""), |_| false);
        assert_eq!(n[0], FIXER_OFF);
        // No repo, so no fixer program is needed.
        assert!(!n.iter().any(|l| l.starts_with("feedback fixer:")), "{n:?}");
        for feature in ["sleep:", "review:", "intentions judge:"] {
            let line = n.iter().find(|l| l.starts_with(feature));
            assert!(
                line.is_some_and(|l| l.contains("dizzi's own agent")),
                "{feature} in {n:?}"
            );
        }
        assert!(n.iter().any(|l| l.starts_with("sleep reports:")), "{n:?}");
        assert!(
            !n.iter()
                .any(|l| l.contains("not found on PATH;") && l.contains("`codex`")),
            "{n:?}"
        );
    }

    #[test]
    fn auto_says_when_it_falls_back_to_claude_and_not_when_codex_is_there() {
        let n = startup(&config(""), |p| p != "codex");
        assert!(
            n.iter()
                .any(|l| l.starts_with("review:") && l.contains("`claude`")),
            "{n:?}"
        );
        let n = startup(&config(""), |_| true);
        assert_eq!(n, vec![FIXER_OFF.to_string()]);
    }

    #[test]
    fn a_named_agent_that_is_missing_is_still_said() {
        let n = startup(&config("[review.reviewer]\nkind = \"codex\"\n"), |_| false);
        assert!(
            n.iter()
                .any(|l| l.starts_with("review:") && l.contains("`codex` not found")),
            "{n:?}"
        );
        let n = startup(&config("[review.reviewer]\nkind = \"dizzi\"\n"), |_| false);
        assert!(
            !n.iter().any(|l| l.starts_with("review:")),
            "dizzi is the running binary: {n:?}"
        );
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
