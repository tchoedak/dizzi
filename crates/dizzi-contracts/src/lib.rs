//! Shared types that cross Dizzi process boundaries. Data only, no behavior
//! beyond trivial conversions. Changes here are protocol changes.

use serde::{Deserialize, Serialize};

/// Lifecycle of a feedback note (inspiration 18.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FeedbackStatus {
    New,
    Working,
    Resolved,
    Wontfix,
    NeedsHuman,
}

impl FeedbackStatus {
    pub const ALL: [FeedbackStatus; 5] = [
        FeedbackStatus::New,
        FeedbackStatus::Working,
        FeedbackStatus::Resolved,
        FeedbackStatus::Wontfix,
        FeedbackStatus::NeedsHuman,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            FeedbackStatus::New => "new",
            FeedbackStatus::Working => "working",
            FeedbackStatus::Resolved => "resolved",
            FeedbackStatus::Wontfix => "wontfix",
            FeedbackStatus::NeedsHuman => "needs-human",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.as_str() == s)
    }

    /// Terminal states are never picked up by the dispatcher again.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            FeedbackStatus::Resolved | FeedbackStatus::Wontfix | FeedbackStatus::NeedsHuman
        )
    }
}

/// Where a note was left from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FeedbackSource {
    Hook,
    Cli,
}

impl FeedbackSource {
    pub fn as_str(self) -> &'static str {
        match self {
            FeedbackSource::Hook => "hook",
            FeedbackSource::Cli => "cli",
        }
    }
}

/// What a note is about. Until episodes exist, anchors point into Claude Code
/// session transcripts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum FeedbackAnchor {
    ClaudeTranscript {
        transcript_path: String,
        session_id: String,
        /// Number of human turns back from the end of the transcript.
        turns_back: u32,
    },
    Unanchored,
}

impl FeedbackAnchor {
    /// Notes with the same key are dispatched to one fixer run.
    pub fn group_key(&self) -> String {
        match self {
            FeedbackAnchor::ClaudeTranscript { session_id, .. } => format!("session:{session_id}"),
            FeedbackAnchor::Unanchored => "unanchored".to_string(),
        }
    }
}

/// Request to record a note.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewFeedback {
    pub comment: String,
    pub anchor: FeedbackAnchor,
    pub cwd: Option<String>,
    pub source: FeedbackSource,
}

/// A recorded note (FeedbackNoteContract).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeedbackNote {
    pub id: String,
    pub comment: String,
    pub anchor: FeedbackAnchor,
    pub cwd: Option<String>,
    pub source: FeedbackSource,
    pub status: FeedbackStatus,
    pub reply: Option<String>,
    pub branch: Option<String>,
    pub pr_url: Option<String>,
    /// Number of transcript entries snapshotted when the note was created.
    pub anchored_entries: u32,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateFeedbackResult {
    pub note: FeedbackNote,
    /// Non-fatal problems the user should see (e.g. transcript unreadable).
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusUpdate {
    pub id: String,
    pub status: FeedbackStatus,
    pub reply: Option<String>,
    pub branch: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListFeedback {
    pub include_closed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetFeedback {
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pong {
    pub version: String,
    /// The daemon's process id.
    #[serde(default)]
    pub pid: u32,
    /// Features the configuration leaves off or unable to run.
    #[serde(default)]
    pub notices: Vec<String>,
}

/// A host session started (Claude Code `SessionStart`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionStarted {
    pub session_id: String,
    pub cwd: Option<String>,
}

/// Text for the hook to inject into the model's context, if any.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HookContext {
    pub context: Option<String>,
}

/// A tool call finished (Claude Code `PostToolUse` / `PostToolUseFailure`,
/// Codex `PostToolUse`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolEnded {
    pub session_id: String,
    pub prompt_id: Option<String>,
    pub tool_use_id: String,
    pub tool_name: String,
    pub tool_input: serde_json::Value,
    /// `ok`, `fail`, `interrupted` or `unknown`.
    pub outcome: String,
    pub exit_code: Option<i32>,
    /// The end of the tool's output, bounded by the client.
    pub output_tail: String,
    pub duration_ms: Option<u64>,
    pub cwd: Option<String>,
    pub transcript_path: Option<String>,
    /// `codex` when the host is Codex (its transcript is a rollout file);
    /// absent for Claude Code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

/// The model is about to end its turn (Claude Code `Stop`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StopRequested {
    pub session_id: String,
    pub prompt_id: Option<String>,
    pub stop_hook_active: bool,
    /// What the model just told the user (`last_assistant_message`), when
    /// the host sends it. Recorded for the gate report, never used to allow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message: Option<String>,
    /// The session's working directory, for intentions in the final
    /// message (intentions.md section 2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

/// `Some` means block the stop with this reason.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StopDecision {
    pub block_reason: Option<String>,
}

/// One recorded tool call (inspiration 3.1).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Episode {
    /// The host's tool_use_id.
    pub id: String,
    pub seq: i64,
    pub session_id: String,
    pub prompt_id: Option<String>,
    pub tool: String,
    /// The command for Bash, the path for edits, a bounded summary otherwise.
    pub summary: String,
    /// `edit`, `verify` or `other`.
    pub kind: String,
    pub verify_class: Option<String>,
    pub outcome: String,
    pub exit_code: Option<i32>,
    pub duration_ms: Option<u64>,
    pub prediction: Option<String>,
    /// `match`, `mismatch` or `unscored`; `None` without a prediction.
    pub verdict: Option<String>,
    pub verdict_detail: Option<String>,
    pub ended_at: i64,
    /// Fingerprint of the repo's source files that differ from the turn's
    /// base commit, after this call; `None` outside git, for read-only
    /// tools, or with the flag off.
    #[serde(default)]
    pub tree_fp: Option<String>,
    /// The repo root the fingerprint was taken in.
    #[serde(default)]
    pub tree_root: Option<String>,
    /// The commit the fingerprint diffs against (`HEAD` at the turn's first
    /// fingerprint in this repo).
    #[serde(default)]
    pub tree_base: Option<String>,
}

/// One evidence-gate decision at `Stop`, as recorded for the gate report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopRecord {
    pub session_id: String,
    pub prompt_id: Option<String>,
    /// The turn's last episode `seq` when the stop arrived (0 if none), so
    /// later episodes are known to come after this decision.
    pub after_seq: i64,
    /// `allow`, `block`, or `shadow-block` (the gate is off, but would have
    /// blocked: the ablation arm).
    pub decision: String,
    /// `no-edits`, `verified`, `loop-guard` or `unverified-edits`.
    pub reason: String,
    /// Edits not followed by a passing check, whatever was decided (the loop
    /// guard allows those too).
    pub unverified: bool,
    /// Whether the final message says the change is unverified; `None` when
    /// the host sent no message.
    pub declared: Option<bool>,
    pub at: i64,
}

/// `gate.report` parameters: stops at or after `since` (unix seconds).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateReportRequest {
    pub since: i64,
}

/// How the evidence gate behaved live, and the item 1 secondary metrics.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GateReport {
    /// Turns that reached `Stop` at least once.
    pub turns: u64,
    /// Turns never blocked, by why the last stop was allowed.
    pub allowed_no_edits: u64,
    pub allowed_verified: u64,
    pub allowed_other: u64,
    /// Turns blocked at least once.
    pub blocked: u64,
    /// Turns with the gate off that it would have blocked.
    pub shadow_blocked: u64,
    /// What blocked turns did next: a check passed and the turn ended
    /// verified; checks ran but the turn still ended unverified; the turn
    /// ended saying it was unverified; or nothing at all.
    pub after_block_verified: u64,
    pub after_block_checks_failed: u64,
    pub after_block_declared: u64,
    pub after_block_nothing: u64,
    /// Blocks whose message already said the change was unverified: the
    /// cost of the gate not trusting declarations.
    pub blocked_while_declared: u64,
    /// Verifications run, how many carried a `predict:` line, and how those
    /// were scored.
    pub verifications: u64,
    pub predicted: u64,
    pub predictions_matched: u64,
    pub predictions_mismatched: u64,
    /// Turns with a failed check, how many later passed, and the median
    /// number of checks from the first failure to the first pass.
    pub turns_with_failure: u64,
    pub recovered: u64,
    pub median_loop_length: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListEpisodes {
    pub session_id: Option<String>,
    pub limit: u32,
}

/// One place-indexed memory (inspiration 4.1): a short claim, true at the
/// place it is attached to and, when it has a verifier, checkable there.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Memory {
    pub id: String,
    /// Normalized remote URL, else the repo root path (D4).
    pub repo_id: String,
    /// `path:<repo-relative path or glob>` or `cmd:<command prefix>`.
    pub place: String,
    /// Regex the tool output must also match for the memory to surface.
    pub cue: Option<String>,
    pub text: String,
    /// `exists:<path>`, `contains:<path>:<regex>` or `absent:<path>:<regex>`.
    pub verifier: Option<String>,
    pub weight: f64,
    /// `active`; `probation` (written by sleep, not yet confirmed by use or
    /// a later verifier pass); `stale` (its verifier failed, or a surfacing
    /// was judged wrong; not surfaced); `archived` (too weak, merged or
    /// retired by sleep; kept for the eval); `rejected` (by the human).
    pub state: String,
    /// `human` (added with `dizzi memory add`) or `sleep`.
    pub source: String,
    pub created_at: i64,
    /// Surfacings shown to the model, and withheld for comparison.
    pub shown: u64,
    pub withheld: u64,
    /// For sleep's memories, the digest references it was formed from
    /// (`e:<episode>`, `p:<session>:<n>`, `b:<session>:<seq>`, `fb-...`).
    #[serde(default)]
    pub evidence: Vec<String>,
    /// Spaced verification (4.4): days between verifier runs, doubling on
    /// each pass from 1 to 64, and when the next run is due. `None` until
    /// the first sleep verifies it.
    #[serde(default)]
    pub verify_interval_days: Option<u32>,
    #[serde(default)]
    pub next_verify_at: Option<i64>,
    /// The memory this one was merged into, when sleep merged it.
    #[serde(default)]
    pub merged_into: Option<String>,
}

/// `dizzi memory add`. The repo is the one containing `cwd`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewMemory {
    pub cwd: String,
    pub place: String,
    pub cue: Option<String>,
    pub text: String,
    pub verifier: Option<String>,
}

/// Memories of the repo containing `cwd`, or of every repo when `cwd` is
/// absent. Rejected memories only with `include_rejected`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListMemories {
    pub cwd: Option<String>,
    pub include_rejected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryRef {
    pub id: String,
}

/// `dizzi sleep`: consolidate recent sessions into memories now. `days`
/// overrides the window (default: since the last completed run).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SleepRequest {
    pub days: Option<u32>,
    /// Run everything, write nothing: no memories, no inbox delivery.
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DroppedProposal {
    pub place: String,
    pub text: String,
    pub reason: String,
}

/// A shown surfacing sleep judged: was the memory `used`, `ignored` or
/// `wrong` in the turn it was shown in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JudgedSurfacing {
    /// The digest reference, `s:<surfacing seq>`.
    pub reference: String,
    pub memory_id: String,
    pub judgment: String,
    pub why: String,
}

/// A change sleep made to one of its own memories: `rewrite` (new text or
/// verifier), `merge` (into another memory, which may get new text) or
/// `archive`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryRevision {
    pub action: String,
    pub memory_id: String,
    pub into: Option<String>,
    pub text: Option<String>,
    pub verifier: Option<String>,
    pub why: String,
}

/// A deterministic change to a memory's weight or state during a sleep:
/// decay, a verifier run, a judgment, archiving.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryChange {
    pub memory_id: String,
    pub repo_id: String,
    pub place: String,
    pub text: String,
    pub from_state: String,
    pub to_state: String,
    pub from_weight: f64,
    pub to_weight: f64,
    /// What happened, in order, e.g. `decay x0.85`, `verifier passed`.
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SleepRepoResult {
    pub repo_id: String,
    pub sessions: u32,
    pub moments: u32,
    pub added: Vec<Memory>,
    /// Proposals, judgments and revisions that failed a check.
    pub dropped: Vec<DroppedProposal>,
    #[serde(default)]
    pub judged: Vec<JudgedSurfacing>,
    #[serde(default)]
    pub revised: Vec<MemoryRevision>,
    /// Why nothing was written for this repo, when something failed.
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SleepReport {
    pub run_id: String,
    /// `ok`, `failed` (some repo failed), `nothing` (no session worth
    /// reading) or `dry-run`.
    pub status: String,
    pub since: i64,
    pub repos: Vec<SleepRepoResult>,
    /// The memory diff, under `~/.dizzi/sleep/`.
    pub diff_path: Option<String>,
    /// Weight and state changes across every repo worked in since the
    /// last sleep.
    #[serde(default)]
    pub changes: Vec<MemoryChange>,
    /// A problem with the run itself, such as inbox delivery failing.
    pub error: Option<String>,
}

/// `memory.report` parameters: surfacings at or after `since` (unix
/// seconds).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryReportRequest {
    pub since: i64,
}

/// Turn outcomes on one arm of the withheld comparison (memory.md section
/// 6). A turn belongs to the arm of its first surfacing, and its outcomes
/// count from that surfacing's tool call to the end of the turn.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ArmOutcomes {
    pub turns: u64,
    /// The gate blocked (or, with it off, would have blocked) a stop.
    pub blocked: u64,
    /// At least one check failed.
    pub failed_check: u64,
    /// A file already edited in the turn was edited again.
    pub re_edited: u64,
    /// Turns followed by another prompt, and how many of those read as a
    /// correction (a wording heuristic, applied alike to both arms).
    pub next_prompt: u64,
    pub corrected: u64,
    /// Turns with a failed check, how many later passed, and the median
    /// number of checks from the first failure to the first pass.
    pub turns_with_failure: u64,
    pub recovered: u64,
    pub median_loop_length: Option<f64>,
}

/// The seeded-recall fixture: memories at known places and a scripted
/// session walking into them, run against the daemon's surfacing config.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SeededRecall {
    /// Surfacings the script should produce, and how many it did.
    pub expected: u64,
    pub surfaced: u64,
    /// Surfacings it should not have produced.
    pub unexpected: u64,
    /// One line per wrong step: what was expected and what came.
    pub misses: Vec<String>,
    /// Why the fixture could not run.
    pub error: Option<String>,
}

/// Memories in the store, by state and by who wrote them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateCount {
    pub state: String,
    pub source: String,
    pub count: u64,
}

/// `dizzi eval memory`: whether surfacing changes turns, and the
/// supporting metrics (memory.md section 6).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MemoryReport {
    pub shown: ArmOutcomes,
    pub withheld: ArmOutcomes,
    /// Turns left out: their first surfacing's tool call has no episode.
    pub unmatched_turns: u64,
    /// Turns whose later surfacings fell on the other arm (still counted
    /// on the first one's arm).
    pub mixed_turns: u64,
    /// Shown surfacings by sleep's judgment.
    pub judged_used: u64,
    pub judged_ignored: u64,
    pub judged_wrong: u64,
    pub unjudged: u64,
    /// Verifier checks before surfacing (3.6), and how many failed.
    pub recall_checks: u64,
    pub recall_failed: u64,
    /// The whole store, and the sleep memories created in the window with
    /// how many of those the human rejected.
    pub memories: Vec<StateCount>,
    pub sleep_created: u64,
    pub sleep_rejected: u64,
    /// Surfacings on each arm, the sessions they fell in, characters
    /// shown and withheld, and the most shown in one session.
    pub surfacings_shown: u64,
    pub surfacings_withheld: u64,
    pub sessions: u64,
    pub chars_shown: u64,
    pub chars_withheld: u64,
    pub max_chars_shown: u64,
    pub seeded: SeededRecall,
}

/// JSON-RPC 2.0 framing: one JSON object per line over the Unix socket.
/// Something to do later, in one repo, with one cue (intentions.md
/// section 1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Intention {
    pub id: String,
    pub repo_id: String,
    /// `next-session`, `date` or `place`.
    pub cue_kind: String,
    /// The date (`YYYY-MM-DD`) or the place; `None` for `next-session`.
    pub cue: Option<String>,
    pub text: String,
    /// `agent` or `human`.
    pub source: String,
    /// `shown` or `withheld`.
    pub arm: String,
    /// `open`, `done`, `dropped` or `expired`.
    pub state: String,
    pub created_session: Option<String>,
    pub created_at: i64,
    pub closed_at: Option<i64>,
    pub reason: Option<String>,
    pub fires: u32,
    /// The judge's verdict (intentions.md section 7): `done`, `not-done`
    /// or `obsolete`.
    #[serde(default)]
    pub judgment: Option<String>,
    #[serde(default)]
    pub judged_at: Option<i64>,
}

/// `intention.add` from the human (`dizzi later add`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewIntention {
    pub cwd: String,
    /// `YYYY-MM-DD`.
    pub on: Option<String>,
    /// A place: `path:<glob>` or `cmd:<prefix>`.
    pub at: Option<String>,
    pub text: String,
}

/// `intention.list`: open intentions in the repo of `cwd` (all repos
/// without one), or every state with `all`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListIntentions {
    pub cwd: Option<String>,
    pub all: bool,
}

/// `intention.close`: mark an intention `done` or `dropped`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloseIntention {
    pub id: String,
    pub state: String,
    pub reason: Option<String>,
}

/// `intention.report` parameters: intentions created at or after `since`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntentionReportRequest {
    pub since: i64,
}

/// One arm of the intention report.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct IntentionArm {
    pub created: u64,
    pub fired: u64,
    pub open: u64,
    pub done: u64,
    pub dropped: u64,
    pub expired: u64,
    /// Done within 7 days of first firing, out of `fired`.
    pub done_within_week: u64,
    /// Fired at least the judge window ago, and of those, judged done
    /// within it: the comparison (intentions.md section 7).
    pub matured: u64,
    pub judged_done: u64,
    pub median_days_to_done: Option<f64>,
}

/// `dizzi eval intentions` (intentions.md section 6).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct IntentionReport {
    pub shown: IntentionArm,
    pub withheld: IntentionArm,
    pub human: IntentionArm,
    pub firings: u64,
    pub sessions_fired: u64,
    pub judge_runs: u64,
    pub judge_failures: u64,
}

/// `intention.judge`: run the judge now.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JudgeRequest {
    pub dry_run: bool,
}

/// One judgment, as reported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JudgedIntention {
    pub id: String,
    pub judgment: String,
    pub why: String,
}

/// What a judge run did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JudgeReport {
    pub repos: u64,
    pub asked: u64,
    pub judged: Vec<JudgedIntention>,
    /// Judgments dropped, and repos whose run failed, with why.
    pub dropped: Vec<String>,
    pub errors: Vec<String>,
}

/// `review.turn`: sent by the background `Stop` hook (review.md section 2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewRequested {
    pub session_id: String,
    pub prompt_id: Option<String>,
    pub stop_hook_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_path: Option<String>,
}

/// `Some` means wake the session with this message.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReviewOutcome {
    pub wake: Option<String>,
}

/// One defect the reviewer reported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    /// `P0` (worst) to `P3`.
    pub severity: String,
    pub file: String,
    pub line: Option<u64>,
    pub summary: String,
    pub failure_scenario: String,
}

/// `review.report` parameters: reviews started at or after `since`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewReportRequest {
    pub since: i64,
}

/// A count under a name (a status, a severity).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamedCount {
    pub name: String,
    pub count: u64,
}

/// One arm of the review comparison. Every claimed turn counts in its arm,
/// whatever became of its review.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewArm {
    pub turns: u64,
    /// Turns followed by a human prompt, and those that read as corrections.
    pub next_prompt: u64,
    pub corrected: u64,
    /// Turns followed by a human turn, and those that edited a file the
    /// reviewed turn edited.
    pub next_turn: u64,
    pub re_edited: u64,
    /// Turns with a finding at or above `wake_at`.
    pub wake_worthy: u64,
    pub statuses: Vec<NamedCount>,
    pub findings: Vec<NamedCount>,
}

/// `dizzi eval review` (review.md section 4).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReviewReport {
    pub reviewed: ReviewArm,
    pub withheld: ReviewArm,
    pub sessions: u64,
    /// Sessions woken, those whose fix turn was linked, and those whose
    /// fix turn changed code.
    pub woke: u64,
    pub fix_linked: u64,
    pub fix_changed_code: u64,
    pub skipped_limit: u64,
    pub invalid_findings: u64,
    pub median_secs: Option<f64>,
    pub max_secs: Option<i64>,
    pub wake_at: String,
}

pub mod rpc {
    use serde::{Deserialize, Serialize};
    use serde_json::Value;

    pub const VERSION: &str = "2.0";

    pub const PING: &str = "ping";
    pub const FEEDBACK_CREATE: &str = "feedback.create";
    pub const FEEDBACK_LIST: &str = "feedback.list";
    pub const FEEDBACK_GET: &str = "feedback.get";
    pub const FEEDBACK_SET_STATUS: &str = "feedback.set_status";
    pub const SESSION_START: &str = "session.start";
    pub const SESSION_STOP: &str = "session.stop";
    pub const EPISODE_END: &str = "episode.end";
    pub const EPISODE_LIST: &str = "episode.list";
    pub const GATE_REPORT: &str = "gate.report";
    pub const MEMORY_ADD: &str = "memory.add";
    pub const MEMORY_LIST: &str = "memory.list";
    pub const MEMORY_GET: &str = "memory.get";
    pub const MEMORY_REJECT: &str = "memory.reject";
    pub const MEMORY_SLEEP: &str = "memory.sleep";
    pub const MEMORY_REPORT: &str = "memory.report";
    pub const REVIEW_TURN: &str = "review.turn";
    pub const REVIEW_REPORT: &str = "review.report";
    pub const INTENTION_ADD: &str = "intention.add";
    pub const INTENTION_LIST: &str = "intention.list";
    pub const INTENTION_CLOSE: &str = "intention.close";
    pub const INTENTION_REPORT: &str = "intention.report";
    pub const INTENTION_JUDGE: &str = "intention.judge";

    pub const PARSE_ERROR: i64 = -32700;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
    pub const NOT_FOUND: i64 = -32001;

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct Request {
        pub jsonrpc: String,
        pub id: u64,
        pub method: String,
        #[serde(default)]
        pub params: Value,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct Response {
        pub jsonrpc: String,
        pub id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub result: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub error: Option<RpcError>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct RpcError {
        pub code: i64,
        pub message: String,
    }
}

/// Filesystem layout under the Dizzi home directory.
/// The kind of a dizzi transcript entry: `session` for a `dizzi_session`
/// entry. Transcripts written before the rename from noesis say
/// `noesis_session`, and still read.
pub fn entry_kind(e: &serde_json::Value) -> Option<&str> {
    let s = e["subtype"].as_str()?;
    s.strip_prefix("dizzi_")
        .or_else(|| s.strip_prefix("noesis_"))
}

pub mod paths {
    use std::io;
    use std::path::{Path, PathBuf};

    /// `$HOME`, or an error. Never falls back to a guess.
    pub fn user_home() -> io::Result<PathBuf> {
        std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))
    }

    /// `$DIZZI_HOME`, else `~/.dizzi`.
    pub fn dizzi_home() -> io::Result<PathBuf> {
        match std::env::var_os("DIZZI_HOME").filter(|h| !h.is_empty()) {
            Some(h) => Ok(PathBuf::from(h)),
            None => default_home(&user_home()?),
        }
    }

    /// `<user home>/.dizzi`. A home left at `~/.noesis` (the name before
    /// the rename) is an error that says how to move it, not a fresh empty
    /// home that would hide its episodes, memory and sessions.
    pub fn default_home(user: &Path) -> io::Result<PathBuf> {
        let home = user.join(".dizzi");
        let old = user.join(".noesis");
        if !home.exists() && old.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "dizzi's home is {} but the data is still at {}; stop the old noesisd, then run: mv {} {}",
                    home.display(),
                    old.display(),
                    old.display(),
                    home.display()
                ),
            ));
        }
        Ok(home)
    }

    pub fn socket_path(home: &Path) -> PathBuf {
        home.join("dizzid.sock")
    }

    /// Notes written by clients while dizzid is unreachable.
    pub fn outbox_dir(home: &Path) -> PathBuf {
        home.join("outbox")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_home_left_under_the_old_name_is_an_error_that_says_how_to_move_it() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(
            paths::default_home(d.path()).unwrap(),
            d.path().join(".dizzi")
        );
        std::fs::create_dir(d.path().join(".noesis")).unwrap();
        let e = paths::default_home(d.path()).unwrap_err().to_string();
        assert!(e.contains("run: mv ") && e.ends_with(".dizzi"), "{e}");
        std::fs::create_dir(d.path().join(".dizzi")).unwrap();
        assert_eq!(
            paths::default_home(d.path()).unwrap(),
            d.path().join(".dizzi")
        );
    }

    #[test]
    fn status_round_trips_through_strings_and_serde() {
        for s in FeedbackStatus::ALL {
            assert_eq!(FeedbackStatus::parse(s.as_str()), Some(s));
            let json = serde_json::to_string(&s).unwrap();
            assert_eq!(json, format!("\"{}\"", s.as_str()));
        }
        assert_eq!(FeedbackStatus::parse("done"), None);
    }

    #[test]
    fn anchor_serializes_with_kind_tag() {
        let a = FeedbackAnchor::ClaudeTranscript {
            transcript_path: "/t.jsonl".into(),
            session_id: "s1".into(),
            turns_back: 2,
        };
        let v = serde_json::to_value(&a).unwrap();
        assert_eq!(v["kind"], "claude-transcript");
        assert_eq!(a.group_key(), "session:s1");
        assert_eq!(FeedbackAnchor::Unanchored.group_key(), "unanchored");
    }
}
