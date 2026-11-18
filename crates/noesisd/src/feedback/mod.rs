//! Feedback loop (inspiration 18, docs/feedback-loop.md).

pub mod brief;
pub mod dispatch;
pub mod fixer;
pub mod git;
pub mod leak;

/// File names inside a note directory (`~/.noesis/feedback/<id>/`).
pub const SNAPSHOT_FILE: &str = "anchored.md";
pub const BRIEF_FILE: &str = "brief.md";
pub const FIXER_LOG_FILE: &str = "fixer.log";

/// Fixer scratch directory inside the worktree; never committed.
pub const FIXER_DIR: &str = ".noesis-fixer";
pub const FIXER_RESULT_FILE: &str = "result.json";
