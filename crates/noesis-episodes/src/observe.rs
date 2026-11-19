//! What a finished tool call showed. Claude Code reports a non-zero Bash exit
//! by firing `PostToolUseFailure` with `error: "Exit code N\n..."` instead of
//! `PostToolUse` (spike O5), so the outcome comes from the event name.
//!
//! The exit status is the shell line's, not the check's: `cargo test | tail`
//! exits with `tail`'s status. When something after the check can set it
//! ([`exit_status_masked`]), the outcome is read from the output's summary
//! lines instead, and is `Unknown` when they say neither.

use std::sync::OnceLock;

use regex::Regex;

use crate::evidence::exit_status_masked;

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

/// The outcome of a verification command. The reported outcome stands
/// unless the command's exit status may not be its own; then the output
/// decides, and saying neither pass nor fail is `Unknown`, never evidence.
pub fn verification_outcome(command: &str, reported: Outcome, output: &str) -> Outcome {
    if !matches!(reported, Outcome::Ok | Outcome::Fail) || !exit_status_masked(command) {
        return reported;
    }
    outcome_from_output(output).unwrap_or(Outcome::Unknown)
}

/// What a check's own summary lines say: `Fail` on any failure line, else
/// `Ok` on a success line, else `None`. Failure wins because filtered
/// output (`| tail`, `| grep`) may keep a passing binary's line next to a
/// failing one's.
pub fn outcome_from_output(output: &str) -> Option<Outcome> {
    static FAIL: OnceLock<Regex> = OnceLock::new();
    static PASS: OnceLock<Regex> = OnceLock::new();
    let fail = FAIL.get_or_init(|| {
        Regex::new(
            r"(?mx)
            \bFAILED\b                                   # cargo, pytest
          | ^\s*(FAIL\b|---\ FAIL:)                     # go, jest, vitest
          | ^error(\[E\d+\])?:                          # cargo, rustc, clippy
          | \berror\ TS\d+                               # tsc
          | (^|[^=\w.])[1-9]\d*\ (failed|failures?|errors?)\b  # pytest, rspec, mypy, jest
          | ^Traceback\ \(most\ recent\ call\ last\)
          | ^npm\ ERR!",
        )
        .expect("valid regex")
    });
    let pass = PASS.get_or_init(|| {
        Regex::new(
            r"(?mix)
            test\ result:\ ok\.                         # cargo test
          | (^|[^=\w.])[1-9]\d*\ (passed|passing)\b    # pytest, jest, mocha
          | ^(ok\s+\S+|PASS\b)                          # go
          | ^\s*Finished\b.*\btarget                     # cargo build, check, clippy
          | \bno\ issues\ found\b                       # mypy
          | \ball\ checks\ passed\b                     # ruff",
        )
        .expect("valid regex")
    });
    if fail.is_match(output) {
        Some(Outcome::Fail)
    } else if pass.is_match(output) {
        Some(Outcome::Ok)
    } else {
        None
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
    fn a_masked_check_is_judged_by_its_output() {
        let piped = "cargo test 2>&1 | tail -5";
        let failed =
            "test result: FAILED. 2 passed; 1 failed\nerror: test failed, to rerun pass `--lib`";
        assert_eq!(
            verification_outcome(piped, Outcome::Ok, failed),
            Outcome::Fail
        );
        assert_eq!(
            verification_outcome(piped, Outcome::Ok, "test result: ok. 5 passed; 0 failed"),
            Outcome::Ok
        );
        // `| grep FAILED` exits 1 when nothing failed.
        assert_eq!(
            verification_outcome("cargo test | grep FAILED", Outcome::Fail, ""),
            Outcome::Unknown
        );
        assert_eq!(
            verification_outcome("./install.sh | grep done", Outcome::Ok, "done"),
            Outcome::Unknown
        );
        // Unmasked: the exit status is the check's own and stands.
        assert_eq!(
            verification_outcome("cargo test", Outcome::Ok, "1 failed"),
            Outcome::Ok
        );
        assert_eq!(
            verification_outcome(piped, Outcome::Interrupted, "1 passed"),
            Outcome::Interrupted
        );
    }

    #[test]
    fn summary_lines_of_common_checks_are_read() {
        let fails = [
            "test result: FAILED. 4 passed; 1 failed; 0 ignored",
            "error: could not compile `x` (lib) due to 2 previous errors",
            "error[E0425]: cannot find value `y` in this scope",
            "FAILED tests/test_a.py::test_b - assert 1 == 2\n=== 1 failed, 3 passed in 0.1s ===",
            "=== 2 errors in 0.3s ===",
            "--- FAIL: TestX (0.00s)\nFAIL\tpkg/x\t0.01s",
            "Tests:       1 failed, 9 passed, 10 total",
            "src/a.ts(3,5): error TS2322: Type 'string' is not assignable",
            "Found 3 errors in 2 files (checked 9 source files)",
            "3 examples, 1 failure",
            "Traceback (most recent call last):\n  File \"x.py\", line 1",
            "Pytest: 1 failed, 2 passed",
        ];
        for out in fails {
            assert_eq!(outcome_from_output(out), Some(Outcome::Fail), "{out}");
        }
        let passes = [
            "test result: ok. 41 passed; 0 failed; 0 ignored",
            "    Finished `dev` profile [unoptimized + debuginfo] target(s) in 3.2s",
            "=== 12 passed in 0.40s ===",
            "ok  \tgithub.com/x/y\t0.012s",
            "Tests:       10 passed, 10 total",
            "  5 passing (12ms)",
            "Success: no issues found in 4 source files",
            "All checks passed!",
            "Pytest: 1 passed",
            // A pipeline's own tally: `96` belongs to `passed=`.
            "test result: ok. 96 passed; 0 failed\nTOTAL passed=96 failed=0",
        ];
        for out in passes {
            assert_eq!(outcome_from_output(out), Some(Outcome::Ok), "{out}");
        }
        for out in [
            "",
            "done",
            "Compiling x v0.1.0",
            "0 failed",
            "warning: unused import",
        ] {
            assert_eq!(outcome_from_output(out), None, "{out}");
        }
    }

    #[test]
    fn observation_describes_itself() {
        let o = Observation::new(Outcome::Fail, Some(1), "1 failed, 2 passed");
        assert_eq!(o.describe(), "exit 1 (1 failed, 2 passed)");
        assert_eq!(Observation::new(Outcome::Ok, None, "").describe(), "exit 0");
    }
}
