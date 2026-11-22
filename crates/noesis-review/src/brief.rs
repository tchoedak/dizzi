//! What the reviewer is told, and what the woken model is told.

use std::fmt::Write;

use noesis_contracts::Finding;

use crate::Severity;

/// Longest excerpt of the task or the final message put in a brief.
pub const MAX_EXCERPT_CHARS: usize = 4000;

/// Findings listed in one wake message; the rest are counted.
pub const MAX_WAKE_FINDINGS: usize = 8;

pub struct Brief<'a> {
    /// The human's prompt for the turn, redacted.
    pub task: Option<&'a str>,
    /// The model's final message, redacted.
    pub final_message: Option<&'a str>,
    /// Repo-relative paths the turn edited.
    pub files: &'a [String],
    /// The commit the turn started from.
    pub base: Option<&'a str>,
    pub schema_path: &'a str,
}

fn excerpt(s: &str) -> String {
    let s = s.trim();
    if s.chars().count() <= MAX_EXCERPT_CHARS {
        return s.to_string();
    }
    let head: String = s.chars().take(MAX_EXCERPT_CHARS).collect();
    format!("{head}\n[... cut at {MAX_EXCERPT_CHARS} characters]")
}

/// The reviewer's instructions (review.md section 2, step 4).
pub fn instructions(b: &Brief) -> String {
    let mut o = String::new();
    let _ = writeln!(
        o,
        "You are reviewing a change another coding agent (a different model) just made in this repository, before the human looks at it. Find defects that would hurt the human or production. You are read-only: do not edit files, and do not run builds or tests (the agent's checks already ran)."
    );
    let _ = writeln!(o);
    let _ = writeln!(o, "## What changed");
    match b.base {
        Some(base) => {
            let _ = writeln!(
                o,
                "The turn started at commit {base}. `git diff {base}` shows everything it changed, committed or not; `git status` shows new files."
            );
        }
        None => {
            let _ = writeln!(
                o,
                "The starting commit is unknown: use `git diff HEAD` and `git status`, and `git log` for commits made in the last hour."
            );
        }
    }
    if b.files.is_empty() {
        let _ = writeln!(o, "Files edited: unknown (changed by commands).");
    } else {
        let _ = writeln!(o, "Files the turn edited:");
        for f in b.files {
            let _ = writeln!(o, "- {f}");
        }
    }
    if let Some(t) = b.task {
        let _ = writeln!(o, "\n## What the human asked\n\n{}", excerpt(t));
    }
    if let Some(m) = b.final_message {
        let _ = writeln!(o, "\n## What the agent told the human\n\n{}", excerpt(m));
    }
    let _ = writeln!(
        o,
        r#"
## What to report

- Correctness bugs, silent failures (swallowed errors, defaults that hide a failure), broken invariants, races, security problems, and changes that do not do what the agent claims.
- Each finding needs a concrete failure scenario: the input or state, and what goes wrong. Read the surrounding code to confirm it; drop what you cannot back up.
- Skip style, naming, formatting, refactors and test suggestions.
- Severity: P0 data loss, security or production breakage; P1 a real bug a user will hit; P2 a real bug in an unlikely path; P3 minor.
- An empty list is a good answer when the change is sound.

Answer with JSON only, matching the schema in {}: {{"findings": [{{"severity", "file", "line", "summary", "failure_scenario"}}]}}. `file` is repo-relative; `line` is null when no single line applies."#,
        b.schema_path
    );
    o
}

/// The message that wakes the session, or `None` when no finding reaches
/// `wake_at`.
pub fn wake_message(findings: &[Finding], wake_at: Severity, reviewer: &str) -> Option<String> {
    let mut worthy: Vec<(&Finding, Severity)> = findings
        .iter()
        .filter_map(|f| Severity::parse(&f.severity).map(|s| (f, s)))
        .filter(|(_, s)| s.reaches(wake_at))
        .collect();
    if worthy.is_empty() {
        return None;
    }
    worthy.sort_by_key(|(_, s)| *s);
    let mut o =
        format!(
        "noesis review: a second model ({reviewer}) read this turn's changes and reports {} {}:\n",
        worthy.len(),
        if worthy.len() == 1 { "possible defect" } else { "possible defects" }
    );
    for (f, s) in worthy.iter().take(MAX_WAKE_FINDINGS) {
        let place = match f.line {
            Some(l) => format!("{}:{l}", f.file),
            None => f.file.clone(),
        };
        let _ = writeln!(
            o,
            "- [{}] {place}: {} Scenario: {}",
            s.name(),
            f.summary,
            f.failure_scenario
        );
    }
    if worthy.len() > MAX_WAKE_FINDINGS {
        let _ = writeln!(o, "- ... and {} more", worthy.len() - MAX_WAKE_FINDINGS);
    }
    o.push_str(
        "Check each against the code; it may be wrong. Fix the real ones and run the checks again. Then tell the human, in one line each, what you fixed and which findings you rejected and why.",
    );
    Some(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(sev: &str, line: Option<u64>) -> Finding {
        Finding {
            severity: sev.into(),
            file: "src/a.rs".into(),
            line,
            summary: "Index can go past the end.".into(),
            failure_scenario: "An empty list panics.".into(),
        }
    }

    #[test]
    fn the_brief_names_the_base_and_files_and_cuts_long_text() {
        let long = "x".repeat(MAX_EXCERPT_CHARS + 10);
        let files = vec!["src/a.rs".to_string()];
        let s = instructions(&Brief {
            task: Some(&long),
            final_message: Some("Done, tests pass."),
            files: &files,
            base: Some("abc123"),
            schema_path: "/run/schema.json",
        });
        assert!(s.contains("git diff abc123"), "{s}");
        assert!(s.contains("- src/a.rs"));
        assert!(s.contains("[... cut at 4000 characters]"));
        assert!(s.contains("Done, tests pass."));
        assert!(s.contains("/run/schema.json"));
        let none = instructions(&Brief {
            task: None,
            final_message: None,
            files: &[],
            base: None,
            schema_path: "s",
        });
        assert!(none.contains("git diff HEAD") && none.contains("changed by commands"));
    }

    #[test]
    fn only_findings_at_the_threshold_wake_worst_first() {
        assert_eq!(wake_message(&[f("P2", None)], Severity::P1, "codex"), None);
        let m = wake_message(
            &[f("P2", None), f("P1", Some(3)), f("P0", None)],
            Severity::P1,
            "codex",
        )
        .unwrap();
        assert!(
            m.contains("(codex)") && m.contains("2 possible defects"),
            "{m}"
        );
        let p0 = m.find("[P0] src/a.rs:").unwrap();
        let p1 = m.find("[P1] src/a.rs:3").unwrap();
        assert!(p0 < p1 && !m.contains("[P2]"), "{m}");
        assert!(m.contains("which findings you rejected"));
    }

    #[test]
    fn a_long_list_is_counted() {
        let many: Vec<Finding> = (0..10).map(|_| f("P1", None)).collect();
        let m = wake_message(&many, Severity::P1, "codex").unwrap();
        assert!(m.contains("... and 2 more"), "{m}");
    }
}
