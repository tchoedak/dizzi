//! What a finished tool call showed. Claude Code reports a non-zero Bash exit
//! by firing `PostToolUseFailure` with `error: "Exit code N\n..."` instead of
//! `PostToolUse` (spike O5), so the outcome comes from the event name.

use std::sync::OnceLock;

use regex::Regex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    Fail,
    Interrupted,
    /// The host reported the call but not how it ended (Codex, when the
    /// rollout has no result for it yet). Never evidence, never scored.
    Unknown,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Fail => "fail",
            Outcome::Interrupted => "interrupted",
            Outcome::Unknown => "unknown",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [
            Outcome::Ok,
            Outcome::Fail,
            Outcome::Interrupted,
            Outcome::Unknown,
        ]
        .into_iter()
        .find(|o| o.as_str() == s)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub outcome: Outcome,
    pub exit_code: Option<i32>,
    pub counts: TestCounts,
}

impl Observation {
    pub fn new(outcome: Outcome, exit_code: Option<i32>, output: &str) -> Self {
        Self {
            outcome,
            exit_code,
            counts: test_counts(output),
        }
    }

    /// Short human description, e.g. `exit 1 (3 failed, 10 passed)`.
    pub fn describe(&self) -> String {
        let head = match (self.outcome, self.exit_code) {
            (Outcome::Ok, _) => "exit 0".to_string(),
            (Outcome::Fail, Some(c)) => format!("exit {c}"),
            (Outcome::Fail, None) => "failure".to_string(),
            (Outcome::Interrupted, _) => "interrupted".to_string(),
            (Outcome::Unknown, _) => "unknown outcome".to_string(),
        };
        match self.counts.describe() {
            Some(c) => format!("{head} ({c})"),
            None => head,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TestCounts {
    pub passed: Option<u32>,
    pub failed: Option<u32>,
}

impl TestCounts {
    pub fn describe(&self) -> Option<String> {
        match (self.failed, self.passed) {
            (Some(f), Some(p)) => Some(format!("{f} failed, {p} passed")),
            (Some(f), None) => Some(format!("{f} failed")),
            (None, Some(p)) => Some(format!("{p} passed")),
            (None, None) => None,
        }
    }
}

/// `N` from `Exit code N` at the start of a failure message.
pub fn exit_code_from_error(error: &str) -> Option<i32> {
    error
        .trim_start()
        .strip_prefix("Exit code ")?
        .split(|c: char| !c.is_ascii_digit() && c != '-')
        .next()?
        .parse()
        .ok()
}

/// Sums every `N passed` / `N failed` in the output: cargo prints one
/// `test result` line per test binary, pytest one summary line.
pub fn test_counts(output: &str) -> TestCounts {
    static PASSED: OnceLock<Regex> = OnceLock::new();
    static FAILED: OnceLock<Regex> = OnceLock::new();
    let passed = PASSED.get_or_init(|| Regex::new(r"(\d+) passed").expect("valid regex"));
    let failed = FAILED.get_or_init(|| Regex::new(r"(\d+) failed").expect("valid regex"));
    let sum = |re: &Regex| -> Option<u32> {
        let mut found = false;
        let mut total: u32 = 0;
        for c in re.captures_iter(output) {
            if let Ok(n) = c[1].parse::<u32>() {
                found = true;
                total = total.saturating_add(n);
            }
        }
        found.then_some(total)
    };
    TestCounts {
        passed: sum(passed),
        failed: sum(failed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_code_is_read_from_failure_text() {
        assert_eq!(exit_code_from_error("Exit code 1\n.:\ntotal 16"), Some(1));
        assert_eq!(exit_code_from_error("Exit code 101"), Some(101));
        assert_eq!(exit_code_from_error("permission denied"), None);
    }

    #[test]
    fn counts_from_cargo_pytest_and_compressed_output() {
        let cargo = "test result: ok. 5 passed; 0 failed; 0 ignored\n\
                     test result: FAILED. 2 passed; 1 failed; 0 ignored";
        assert_eq!(
            test_counts(cargo),
            TestCounts {
                passed: Some(7),
                failed: Some(1)
            }
        );
        assert_eq!(
            test_counts("===== 1 failed, 3 passed in 0.12s ====="),
            TestCounts {
                passed: Some(3),
                failed: Some(1)
            }
        );
        // rtk's compressed form, observed in spike O5.
        assert_eq!(
            test_counts("Pytest: 1 passed"),
            TestCounts {
                passed: Some(1),
                failed: None
            }
        );
        assert_eq!(test_counts("Compiling x"), TestCounts::default());
    }

    #[test]
    fn observation_describes_itself() {
        let o = Observation::new(Outcome::Fail, Some(1), "1 failed, 2 passed");
        assert_eq!(o.describe(), "exit 1 (1 failed, 2 passed)");
        assert_eq!(Observation::new(Outcome::Ok, None, "").describe(), "exit 0");
    }
}
