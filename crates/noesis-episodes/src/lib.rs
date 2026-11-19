//! Pure episode logic shared by `noesisd` (live hooks) and `noesis eval`
//! (offline replay), so both apply exactly the same rules. No IO.
//!
//! - [`evidence`]: which tool calls are code edits and which are verification.
//! - [`observe`]: what a finished tool call showed (exit code, test counts).
//! - [`predict`]: `predict:` lines, and prediction vs observation (2.1, 2.2).
//! - [`gate`]: the evidence-gated done rule (2.6).
//! - [`codex`]: Codex hook and rollout shapes.
//! - [`tree`]: working-tree changes, so edits count however they were made.
//! - [`replay`]: Claude Code transcripts to turns of events (D9 baseline).
//! - [`report`]: the live gate report and item 1 secondary metrics.

pub mod codex;
pub mod evidence;
pub mod gate;
pub mod observe;
pub mod predict;
pub mod prompts;
pub mod replay;
pub mod report;
pub mod tree;
