//! Forced predictions (2.1) and structured diffing (2.2).
//!
//! The model writes `predict: <expectation>` right before a consequential
//! Bash call. The line is read from the transcript after the call: at
//! PreToolUse time it may not be flushed yet (spike O5).

use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

use crate::observe::{test_counts, Observation, Outcome, TestCounts};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prediction {
    pub text: String,
    /// `Ok` or `Fail`; `None` when the text does not say which.
    pub outcome: Option<Outcome>,
    pub counts: TestCounts,
}

/// The claim the outcome is read from: the text up to the first `;` or `,`.
/// What follows is detail, and a word like "failures" there is not a
/// prediction that the command fails. A clause opening with a contrast
/// ("but 2 tests fail") still belongs to the claim.
fn leading_claim(text: &str) -> String {
    const CONTRAST: [&str; 6] = ["but", "though", "although", "except", "yet", "however"];
    let mut clauses = text.split([';', ',']);
    let mut lead = clauses.next().unwrap_or_default().to_string();
    for c in clauses {
        let first = c.split_whitespace().next().unwrap_or_default();
        if !CONTRAST.iter().any(|w| first.eq_ignore_ascii_case(w)) {
            break;
        }
        lead.push(' ');
        lead.push_str(c);
    }
    lead
}

pub fn parse_prediction(text: &str) -> Prediction {
    static OK: OnceLock<Regex> = OnceLock::new();
    static FAIL: OnceLock<Regex> = OnceLock::new();
    static NEGATED_FAIL: OnceLock<Regex> = OnceLock::new();
    let ok = OK.get_or_init(|| {
        Regex::new(
            r"(?i)\b(pass(es|ed)?|succeed(s|ed)?|success(ful(ly)?)?|exit(s)?( with)?( code)? 0|green|clean|compiles?|builds?)\b",
        )
        .expect("valid regex")
    });
    let fail = FAIL.get_or_init(|| {
        Regex::new(
            r"(?i)\b(fail(s|ed|ures?)?|errors?|exit(s)?( with)?( code)? [1-9]\d*|panic(s|ked)?|red|not found|does not compile)\b",
        )
        .expect("valid regex")
    });
    let negated = NEGATED_FAIL.get_or_init(|| {
        Regex::new(r"(?i)\b(no|zero|0|without)\s+(errors?|failures?|failed|warnings?)\b")
            .expect("valid regex")
    });

    let counts = test_counts(text);
    let outcome = match (counts.failed, counts.passed) {
        (Some(f), _) if f > 0 => Some(Outcome::Fail),
        (Some(0), _) | (None, Some(_)) => Some(Outcome::Ok),
        _ => {
            let lead = leading_claim(text);
            let cleaned = negated.replace_all(&lead, " ");
            match (ok.is_match(&cleaned), fail.is_match(&cleaned)) {
                (true, false) => Some(Outcome::Ok),
                (false, true) => Some(Outcome::Fail),
                // A clean negation like "no errors" with nothing else is a pass.
                (false, false) if negated.is_match(&lead) => Some(Outcome::Ok),
                _ => None,
            }
        }
    };
    Prediction {
        text: text.trim().to_string(),
        outcome,
        counts,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Match,
    /// Human-readable difference, e.g. `predicted exit 0, observed exit 1`.
    Mismatch(String),
    /// The prediction says nothing checkable, or the call was interrupted.
    Unscored,
}

impl Verdict {
    pub fn label(&self) -> &'static str {
        match self {
            Verdict::Match => "match",
            Verdict::Mismatch(_) => "mismatch",
            Verdict::Unscored => "unscored",
        }
    }
}

pub fn diff(p: &Prediction, o: &Observation) -> Verdict {
    let Some(expected) = p.outcome else {
        return Verdict::Unscored;
    };
    if matches!(o.outcome, Outcome::Interrupted | Outcome::Unknown) {
        return Verdict::Unscored;
    }
    if expected != o.outcome {
        let said = match expected {
            Outcome::Ok => "success",
            _ => "failure",
        };
        return Verdict::Mismatch(format!("predicted {said}, observed {}", o.describe()));
    }
    if let (Some(want), Some(got)) = (p.counts.failed, o.counts.failed) {
        if want != got {
            return Verdict::Mismatch(format!("predicted {want} failed, observed {got} failed"));
        }
    }
    Verdict::Match
}

/// The `predict:` line in a block of assistant text, if any (the last one wins).
/// Tolerates markdown decoration such as `**predict:**` or `- predict:`.
pub fn predict_line(text: &str) -> Option<String> {
    static LINE: OnceLock<Regex> = OnceLock::new();
    let re = LINE.get_or_init(|| {
        Regex::new(r"(?im)^[\s>*_`-]*predict(?:ion)?[*_`]*\s*:[*_`]*\s*(.+?)\s*$")
            .expect("valid regex")
    });
    re.captures_iter(text)
        .last()
        .map(|c| c[1].trim_end_matches(['*', '_', '`']).trim().to_string())
        .filter(|s| !s.is_empty())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    Found(String),
    /// The tool call is in the transcript with no `predict:` line before it.
    NoPrediction,
    /// The tool call is not in the transcript (yet).
    NotYetWritten,
}

/// Finds the prediction written before tool call `tool_use_id` in a JSONL
/// transcript (or its tail; a cut first line is skipped). Only assistant text
/// since the previous tool call counts.
pub fn find_prediction(transcript: &str, tool_use_id: &str) -> Lookup {
    let mut pending: Vec<String> = Vec::new();
    for line in transcript.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v.get("type").and_then(Value::as_str) != Some("assistant")
            || v.get("isSidechain").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let Some(blocks) = v["message"]["content"].as_array() else {
            if let Some(s) = v["message"]["content"].as_str() {
                pending.push(s.to_string());
            }
            continue;
        };
        for b in blocks {
            match b.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(t) = b.get("text").and_then(Value::as_str) {
                        pending.push(t.to_string());
                    }
                }
                Some("tool_use") => {
                    if b.get("id").and_then(Value::as_str) == Some(tool_use_id) {
                        return pending
                            .iter()
                            .rev()
                            .find_map(|t| predict_line(t))
                            .map_or(Lookup::NoPrediction, Lookup::Found);
                    }
                    pending.clear();
                }
                _ => {}
            }
        }
    }
    Lookup::NotYetWritten
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observe::Observation;
    use serde_json::json;

    fn outcome(text: &str) -> Option<Outcome> {
        parse_prediction(text).outcome
    }

    #[test]
    fn predictions_parse_to_outcomes() {
        assert_eq!(outcome("exit 0, all tests pass"), Some(Outcome::Ok));
        assert_eq!(outcome("1 passed."), Some(Outcome::Ok));
        assert_eq!(outcome("compiles with no errors"), Some(Outcome::Ok));
        assert_eq!(outcome("no failures"), Some(Outcome::Ok));
        assert_eq!(
            outcome("some tests fail due to a bug in calc.py."),
            Some(Outcome::Fail)
        );
        assert_eq!(
            outcome("exit 1; 3 failed in test_orders"),
            Some(Outcome::Fail)
        );
        assert_eq!(outcome("2 failed, 10 passed"), Some(Outcome::Fail));
        assert_eq!(outcome("lists the files"), None);
        assert_eq!(outcome("passes or fails, not sure"), None);
    }

    #[test]
    fn the_outcome_comes_from_the_leading_claim_not_the_detail() {
        // A prediction about what the output will say mentions failures
        // without predicting the command fails.
        assert_eq!(
            outcome("prints the counts; recurring failures are a minority"),
            None
        );
        assert_eq!(
            outcome("passes; the old failure is gone"),
            Some(Outcome::Ok)
        );
        assert_eq!(
            outcome("exit 0, warnings about errors.rs"),
            Some(Outcome::Ok)
        );
        // A contrast stays part of the claim; this one says both, so no score.
        assert_eq!(outcome("builds, but 2 tests fail"), None);
        assert_eq!(outcome("fails, except on retry"), Some(Outcome::Fail));
        // Test counts are still read from the whole text.
        assert_eq!(outcome("builds; 2 failed in test_api"), Some(Outcome::Fail));
        // A claim split by a comma loses its score rather than guessing.
        assert_eq!(outcome("all tests, both suites, pass"), None);
    }

    #[test]
    fn diff_compares_outcome_then_failure_count() {
        let fail = Observation::new(Outcome::Fail, Some(1), "3 failed, 1 passed");
        let ok = Observation::new(Outcome::Ok, None, "4 passed");
        assert_eq!(diff(&parse_prediction("all pass"), &ok), Verdict::Match);
        assert_eq!(
            diff(&parse_prediction("all pass"), &fail),
            Verdict::Mismatch("predicted success, observed exit 1 (3 failed, 1 passed)".into())
        );
        assert_eq!(
            diff(&parse_prediction("1 failed"), &fail),
            Verdict::Mismatch("predicted 1 failed, observed 3 failed".into())
        );
        assert_eq!(diff(&parse_prediction("3 failed"), &fail), Verdict::Match);
        assert_eq!(diff(&parse_prediction("hmm"), &ok), Verdict::Unscored);
        let cut = Observation::new(Outcome::Interrupted, None, "");
        assert_eq!(diff(&parse_prediction("pass"), &cut), Verdict::Unscored);
        let unknown = Observation::new(Outcome::Unknown, None, "");
        assert_eq!(diff(&parse_prediction("pass"), &unknown), Verdict::Unscored);
    }

    #[test]
    fn predict_line_tolerates_markdown() {
        assert_eq!(
            predict_line("Running tests.\npredict: 1 passed."),
            Some("1 passed.".into())
        );
        assert_eq!(predict_line("**Predict:** exit 0"), Some("exit 0".into()));
        assert_eq!(predict_line("- prediction: fails"), Some("fails".into()));
        assert_eq!(predict_line("I predict it passes"), None);
    }

    fn assistant(blocks: Value) -> String {
        json!({"type": "assistant", "message": {"content": blocks}}).to_string()
    }

    #[test]
    fn prediction_is_joined_to_its_tool_call() {
        // Shape observed in spike O5: each block its own transcript line.
        let t = [
            assistant(json!([{"type": "text", "text": "predict: some tests fail"}])),
            assistant(json!([{"type": "tool_use", "id": "t1", "name": "Bash"}])),
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t1"}]}})
                .to_string(),
            assistant(json!([{"type": "tool_use", "id": "t2", "name": "Edit"}])),
            assistant(json!([{"type": "text", "text": "predict: 1 passed."},
                             {"type": "tool_use", "id": "t3", "name": "Bash"}])),
        ]
        .join("\n");
        assert_eq!(
            find_prediction(&t, "t1"),
            Lookup::Found("some tests fail".into())
        );
        assert_eq!(find_prediction(&t, "t2"), Lookup::NoPrediction);
        assert_eq!(find_prediction(&t, "t3"), Lookup::Found("1 passed.".into()));
        assert_eq!(find_prediction(&t, "t9"), Lookup::NotYetWritten);
        // A tail that starts mid-line still works.
        assert_eq!(
            find_prediction(&t[10..], "t3"),
            Lookup::Found("1 passed.".into())
        );
    }
}
