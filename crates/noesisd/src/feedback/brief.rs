//! FeedbackBriefTransform: assembles the fixer brief and prompt. Pure.

use noesis_contracts::FeedbackNote;

use crate::util::truncate;

pub struct BriefInput<'a> {
    pub notes: &'a [FeedbackNote],
    /// Rendered, already-redacted anchored events.
    pub events: &'a str,
    pub open_notes: &'a [FeedbackNote],
    pub noesis_version: &'a str,
}

pub fn build_brief(input: &BriefInput<'_>) -> String {
    let mut out = String::from("# Noesis feedback brief\n\n");
    out.push_str(&format!(
        "Noesis version running when the feedback was left: {}\n\n",
        input.noesis_version
    ));
    out.push_str("## Feedback\n\n");
    for n in input.notes {
        out.push_str(&format!(
            "- **{}** (via {}, cwd `{}`): {}\n",
            n.id,
            n.source.as_str(),
            n.cwd.as_deref().unwrap_or("?"),
            n.comment
        ));
    }
    out.push_str("\n## What happened (anchored session events, redacted)\n\n");
    if input.events.trim().is_empty() {
        out.push_str("_No events were anchored to this feedback._\n\n");
    } else {
        out.push_str(input.events);
        out.push('\n');
    }
    out.push_str("## Other open feedback (check for duplicates and shared root causes)\n\n");
    if input.open_notes.is_empty() {
        out.push_str("_None._\n");
    } else {
        for n in input.open_notes {
            out.push_str(&format!(
                "- {} [{}]{}: {}\n",
                n.id,
                n.status.as_str(),
                n.branch
                    .as_deref()
                    .map(|b| format!(" branch `{b}`"))
                    .unwrap_or_default(),
                truncate(&n.comment, 200)
            ));
        }
    }
    out
}

/// Instructions for the headless fixer agent (docs/feedback-loop.md section 4).
pub fn fixer_prompt(brief_path: &str, result_path: &str, branch: &str) -> String {
    format!(
        "You are a fixer agent improving Noesis, a coding agent harness, from human feedback.\n\
         You are in a git worktree of the Noesis repo on branch `{branch}`.\n\
         \n\
         Read the feedback brief at `{brief_path}`. Then read AGENTS.md, docs/inspiration.md, \
         docs/decisions.md, docs/feedback-loop.md and .vizeng/internals.model.md as needed.\n\
         \n\
         Protocol:\n\
         1. Locate: map the feedback to inspiration idea numbers and abstractions.\n\
         2. Reproduce: show the behavior, ideally as a failing test built from the brief's events. \
            If you cannot reproduce it, say what you tried.\n\
         3. Classify: bug, mechanism tuning, design question, or no change. A design question \
            becomes a doc change or a vizeng `note`, not code.\n\
         4. Look wider: check the other open feedback in the brief for the same pattern; fix the \
            class of problem, not just the instance.\n\
         5. Implement: tests first; keep `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` \
            and `cargo test` clean.\n\
         6. Commit your work on the current branch with a clear message. Do not push, do not \
            create branches, do not touch other worktrees.\n\
         \n\
         Hard rules:\n\
         - The brief contains private session content from other projects. Never copy its event \
           text verbatim into the repo, commit messages or your reply. Synthesize minimal fixtures \
           instead. A leak gate will block the push if you do.\n\
         - Never write literal credentials, even fake ones; build test secrets at runtime.\n\
         - Do not weaken safety code (noesis-reflex, ratchet floors) to satisfy feedback; flag it \
           in your reply instead.\n\
         \n\
         When finished, write `{result_path}` as JSON: \
         {{\"status\": \"resolved\" | \"wontfix\" | \"needs-human\", \"reply\": \"<what you found, what you \
         changed, which commands you ran and their results>\"}}. \
         Use \"resolved\" only if you committed a change.\n"
    )
}

/// PR title: note id plus the comment cut at a word boundary.
pub fn pr_title(id: &str, comment: &str) -> String {
    const MAX: usize = 60;
    let comment = comment.split_whitespace().collect::<Vec<_>>().join(" ");
    if comment.chars().count() <= MAX {
        return format!("feedback {id}: {comment}");
    }
    let mut out = String::new();
    for word in comment.split(' ') {
        if out.chars().count() + word.chars().count() + 1 > MAX {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    if out.is_empty() {
        out = comment.chars().take(MAX).collect();
    }
    let out = out.trim_end_matches(|c: char| c.is_ascii_punctuation());
    format!("feedback {id}: {out}...")
}

/// Branch-safe slug from the first words of a comment.
pub fn slug(comment: &str) -> String {
    let words: Vec<String> = comment
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .take(5)
        .map(|w| w.to_ascii_lowercase())
        .collect();
    let s: String = words.join("-").chars().take(40).collect();
    let s = s.trim_end_matches('-').to_string();
    if s.is_empty() {
        "note".to_string()
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use noesis_contracts::{FeedbackAnchor, FeedbackSource, FeedbackStatus};

    fn note(id: &str, comment: &str) -> FeedbackNote {
        FeedbackNote {
            id: id.into(),
            comment: comment.into(),
            anchor: FeedbackAnchor::Unanchored,
            cwd: Some("/w".into()),
            source: FeedbackSource::Hook,
            status: FeedbackStatus::New,
            reply: None,
            branch: None,
            pr_url: None,
            anchored_entries: 0,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn pr_title_cuts_at_word_boundary_without_counts() {
        assert_eq!(pr_title("fb-1", "short  note"), "feedback fb-1: short note");
        let long = "noesis status tells me noesisd is not running but not how to fix it. When down";
        let t = pr_title("fb-1", long);
        assert_eq!(
            t,
            "feedback fb-1: noesis status tells me noesisd is not running but not how to..."
        );
        assert!(!t.contains("truncated"));
        let one_word = "x".repeat(80);
        assert!(pr_title("fb-1", &one_word).ends_with(&format!("{}...", "x".repeat(60))));
    }

    #[test]
    fn slug_is_branch_safe() {
        assert_eq!(
            slug("The harness asked TOO many questions!"),
            "the-harness-asked-too-many"
        );
        assert_eq!(slug("!!!"), "note");
        assert_eq!(slug("ünïcode only"), "n-code-only");
    }

    #[test]
    fn brief_contains_feedback_events_and_open_notes() {
        let notes = [note("fb-1", "too chatty")];
        let open = [note("fb-2", "slow hook")];
        let b = build_brief(&BriefInput {
            notes: &notes,
            events: "#### user (u1)\nhello\n",
            open_notes: &open,
            noesis_version: "0.0.1",
        });
        assert!(b.contains("**fb-1** (via hook, cwd `/w`): too chatty"));
        assert!(b.contains("#### user (u1)"));
        assert!(b.contains("- fb-2 [new]: slow hook"));
    }

    #[test]
    fn prompt_names_paths_and_branch() {
        let p = fixer_prompt(
            ".noesis-fixer/brief.md",
            ".noesis-fixer/result.json",
            "feedback/x",
        );
        assert!(p.contains("`.noesis-fixer/brief.md`"));
        assert!(p.contains("`.noesis-fixer/result.json`"));
        assert!(p.contains("branch `feedback/x`"));
    }
}
