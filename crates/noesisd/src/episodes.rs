//! PredictionLoopOrchestrator (build item 1): records each finished tool call
//! as an episode, scores the model's `predict:` line against what happened,
//! and applies the evidence gate at `Stop`. The rules themselves live in the
//! pure `noesis-episodes` crate; this module does the IO around them.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, Result};
use noesis_contracts::{
    Episode, GateReport, GateReportRequest, HookContext, ListEpisodes, SessionStarted,
    StopDecision, StopRecord, StopRequested, ToolEnded,
};
use noesis_episodes::codex;
use noesis_episodes::evidence::{classify, exit_status_masked, CallKind, PATCH_TOOL};
use noesis_episodes::gate::{
    declares_unverified, evaluate, unverified_edits, AllowReason, GateDecision, TurnEvent,
};
use noesis_episodes::observe::{verification_outcome, Observation, Outcome};
use noesis_episodes::predict::{diff, find_prediction, parse_prediction, Lookup, Verdict};
use noesis_episodes::report::{gate_report, stops_by_turn, TurnLog};
use noesis_episodes::tree::{with_tree_changes, Step, TreeState};
use serde_json::Value;

use crate::config::PredictionConfig;
use crate::log;
use crate::sources::worktree;
use crate::store::episodes::{EpisodeStore, NewEpisode};
use crate::util::truncate;

/// Injected at session start when predictions are on (2.1).
pub const PREDICT_INSTRUCTION: &str = "noesis: before each consequential Bash command (tests, \
builds, type checks, scripts, migrations), write one line `predict: <what you expect>` right \
before the call, e.g. `predict: exit 1, 2 failed in test_orders.py` or `predict: passes`. \
Noesis compares it with what actually happens and tells you when you were wrong.";

/// How much of the transcript end to scan for a prediction.
const TRANSCRIPT_TAIL_BYTES: u64 = 512 * 1024;
/// The transcript may lag the hook (spike O5): retry briefly, then give up.
const PREDICTION_RETRIES: u32 = 8;
const PREDICTION_RETRY_DELAY: Duration = Duration::from_millis(25);
const OUTPUT_TAIL_CHARS: usize = 4000;
const SUMMARY_CHARS: usize = 400;
/// Tools that cannot change files. They get a tree fingerprint only as the
/// first of a turn (the baseline), so most calls skip the git work.
const READ_ONLY_TOOLS: [&str; 9] = [
    "Read",
    "Grep",
    "Glob",
    "LS",
    "NotebookRead",
    "WebFetch",
    "WebSearch",
    "TodoWrite",
    "ToolSearch",
];

struct Snapshot {
    root: String,
    base: String,
    fp: String,
}

pub struct EpisodeService {
    store: Arc<EpisodeStore>,
    cfg: PredictionConfig,
}

impl EpisodeService {
    pub fn new(store: Arc<EpisodeStore>, cfg: PredictionConfig) -> Self {
        Self { store, cfg }
    }

    pub fn session_start(&self, s: &SessionStarted) -> HookContext {
        log!("session {} started", s.session_id);
        HookContext {
            context: (self.cfg.episodes && self.cfg.predictions)
                .then(|| PREDICT_INSTRUCTION.to_string()),
        }
    }

    pub fn tool_ended(&self, t: ToolEnded) -> Result<HookContext> {
        if !self.cfg.episodes {
            return Ok(HookContext::default());
        }
        let outcome =
            Outcome::parse(&t.outcome).ok_or_else(|| anyhow!("unknown outcome {:?}", t.outcome))?;
        let kind = classify(&t.tool_name, &t.tool_input);
        let outcome = match &kind {
            CallKind::Verification(_) if self.cfg.masked_checks => {
                let command = t.tool_input.get("command").and_then(Value::as_str);
                verification_outcome(command.unwrap_or(""), outcome, &t.output_tail)
            }
            _ => outcome,
        };
        let observation = Observation::new(outcome, t.exit_code, &t.output_tail);

        let prediction = if self.cfg.predictions && t.tool_name == "Bash" {
            t.transcript_path
                .as_deref()
                .and_then(|p| self.prediction_for(Path::new(p), &t.tool_use_id, t.host.as_deref()))
        } else {
            None
        };
        let verdict = prediction
            .as_deref()
            .map(|p| diff(&parse_prediction(p), &observation));

        let class = match &kind {
            CallKind::Verification(c) => c.clone(),
            _ => program_of(&t.tool_input),
        };
        let tree = self.tree_snapshot(&t)?;
        let inserted = self.store.insert(&NewEpisode {
            id: t.tool_use_id.clone(),
            session_id: t.session_id.clone(),
            prompt_id: t.prompt_id.clone(),
            cwd: t.cwd.clone(),
            tool: t.tool_name.clone(),
            summary: summarize(&t.tool_name, &t.tool_input),
            kind: kind.label().to_string(),
            verify_class: match &kind {
                CallKind::Verification(c) => Some(c.clone()),
                _ => None,
            },
            outcome: outcome.as_str().to_string(),
            exit_code: t.exit_code,
            output_tail: tail_chars(&t.output_tail, OUTPUT_TAIL_CHARS),
            duration_ms: t.duration_ms,
            prediction: prediction.clone(),
            verdict: verdict.as_ref().map(|v| v.label().to_string()),
            verdict_detail: match &verdict {
                Some(Verdict::Mismatch(d)) => Some(d.clone()),
                _ => None,
            },
            tree_fp: tree.as_ref().map(|s| s.fp.clone()),
            tree_root: tree.as_ref().map(|s| s.root.clone()),
            tree_base: tree.map(|s| s.base),
            transcript_path: t.transcript_path.clone(),
            host: t.host.clone(),
        })?;
        if !inserted {
            log!(
                "episode {} already recorded; ignoring repeat",
                t.tool_use_id
            );
            return Ok(HookContext::default());
        }

        let context = match &verdict {
            Some(Verdict::Mismatch(detail)) => {
                let streak = self.store.record_verdict(&t.session_id, &class, true)?;
                log!(
                    "{} prediction error on `{class}` ({detail}), streak {streak}",
                    t.tool_use_id
                );
                self.surprise_message(&class, detail, streak)
            }
            Some(Verdict::Match) => {
                self.store.record_verdict(&t.session_id, &class, false)?;
                None
            }
            _ => None,
        };
        Ok(HookContext { context })
    }

    /// The working-tree snapshot after this call, if one is needed. The base
    /// is the commit from the turn's first snapshot in the same repo, so a
    /// commit during the turn changes nothing. A git failure is logged and
    /// recorded as no snapshot: this is not a safety path, and the
    /// tool-based rule still applies.
    fn tree_snapshot(&self, t: &ToolEnded) -> Result<Option<Snapshot>> {
        let Some(cwd) = t.cwd.as_deref().filter(|_| self.cfg.tree_changes) else {
            return Ok(None);
        };
        let turn = self.store.turn(&t.session_id, t.prompt_id.as_deref())?;
        let snap = || -> Result<Option<Snapshot>> {
            let Some(root) = worktree::repo_root(Path::new(cwd))? else {
                return Ok(None);
            };
            let root_s = root.display().to_string();
            let earlier = turn
                .iter()
                .find(|e| e.tree_root.as_deref() == Some(root_s.as_str()));
            if earlier.is_some() && READ_ONLY_TOOLS.contains(&t.tool_name.as_str()) {
                return Ok(None);
            }
            let base = match earlier.and_then(|e| e.tree_base.clone()) {
                Some(b) => b,
                None => worktree::head(&root)?,
            };
            let fp = worktree::fingerprint(&root, &base)?;
            Ok(Some(Snapshot {
                root: root_s,
                base,
                fp,
            }))
        };
        Ok(match snap() {
            Ok(s) => s,
            Err(e) => {
                log!("tree snapshot for {} failed: {e:#}", t.tool_use_id);
                None
            }
        })
    }

    fn surprise_message(&self, class: &str, detail: &str, streak: u32) -> Option<String> {
        if !self.cfg.surprise_context {
            return None;
        }
        let n = self.cfg.investigate_after;
        if n > 0 && streak >= n {
            return Some(format!(
                "noesis: {streak} prediction errors in a row on `{class}` (latest: {detail}). \
                 Your model of this code is off. Stop editing and investigate: read the failing \
                 output and the code it points to, state a new hypothesis, then predict again."
            ));
        }
        Some(format!(
            "noesis prediction error: {detail}. Before editing again, re-read the output and \
             say what you misunderstood."
        ))
    }

    /// The `predict:` line written before this call, waiting briefly for the
    /// transcript to catch up. Read errors are logged, not fatal: a missing
    /// prediction must not break the session.
    fn prediction_for(
        &self,
        transcript: &Path,
        tool_use_id: &str,
        host: Option<&str>,
    ) -> Option<String> {
        let find = if host == Some("codex") {
            codex::find_prediction
        } else {
            find_prediction
        };
        for attempt in 0..=PREDICTION_RETRIES {
            let tail = match read_tail(transcript, TRANSCRIPT_TAIL_BYTES) {
                Ok(t) => t,
                Err(e) => {
                    log!("read transcript {} failed: {e:#}", transcript.display());
                    return None;
                }
            };
            match find(&tail, tool_use_id) {
                Lookup::Found(p) => return Some(p),
                Lookup::NoPrediction => return None,
                Lookup::NotYetWritten if attempt < PREDICTION_RETRIES => {
                    thread::sleep(PREDICTION_RETRY_DELAY)
                }
                Lookup::NotYetWritten => {
                    log!("{tool_use_id} not in transcript after retries; prediction unread");
                }
            }
        }
        None
    }

    pub fn stop(&self, s: &StopRequested) -> Result<StopDecision> {
        if !self.cfg.episodes {
            return Ok(StopDecision::default());
        }
        let episodes = self.store.turn(&s.session_id, s.prompt_id.as_deref())?;
        let events: Vec<TurnEvent> = if self.cfg.tree_changes {
            let steps: Vec<Step> = episodes
                .iter()
                .map(|e| Step {
                    event: turn_event(e),
                    tree: match (&e.tree_root, &e.tree_fp) {
                        (Some(root), Some(fp)) => Some(TreeState {
                            root: root.clone(),
                            fp: fp.clone(),
                        }),
                        _ => None,
                    },
                })
                .collect();
            with_tree_changes(&steps)
        } else {
            episodes.iter().map(turn_event).collect()
        };
        let decision = evaluate(&events, s.stop_hook_active);
        let gate_on = self.cfg.evidence_gate;
        let (recorded, reason) = match &decision {
            GateDecision::Block(_) if gate_on => ("block", "unverified-edits"),
            // Gate off: allow, but record what it would have done, so the
            // ablation arm is measured too.
            GateDecision::Block(_) => ("shadow-block", "unverified-edits"),
            GateDecision::Allow(AllowReason::LoopGuard) => ("allow", "loop-guard"),
            GateDecision::Allow(AllowReason::NoEdits) => ("allow", "no-edits"),
            GateDecision::Allow(AllowReason::Verified) => ("allow", "verified"),
        };
        log!(
            "stop {} turn {}: {recorded} ({reason})",
            s.session_id,
            s.prompt_id.as_deref().unwrap_or("-")
        );
        let record = StopRecord {
            session_id: s.session_id.clone(),
            prompt_id: s.prompt_id.clone(),
            after_seq: 0,
            decision: recorded.into(),
            reason: reason.into(),
            unverified: unverified_edits(&events) == Some(true),
            declared: s.last_message.as_deref().map(declares_unverified),
            at: 0,
        };
        // The report is measurement: losing a row must not change the
        // decision, but it is logged, never dropped silently.
        if let Err(e) = self.store.insert_stop(&record) {
            log!("record stop for {} failed: {e:#}", s.session_id);
        }
        Ok(StopDecision {
            block_reason: match decision {
                GateDecision::Block(reason) if gate_on => match last_check_detail(&episodes) {
                    Some(detail) => Some(format!("{reason} {detail}")),
                    None => Some(reason),
                },
                _ => None,
            },
        })
    }

    /// The live gate report over stops at or after `since`.
    pub fn report(&self, r: &GateReportRequest) -> Result<GateReport> {
        let mut turns = Vec::new();
        for ((session, prompt), stops) in stops_by_turn(self.store.stops_since(r.since)?) {
            let episodes = self.store.turn(&session, prompt.as_deref())?;
            turns.push((episodes, stops));
        }
        let logs: Vec<TurnLog> = turns
            .iter()
            .map(|(episodes, stops)| TurnLog { episodes, stops })
            .collect();
        Ok(gate_report(&logs))
    }

    pub fn list(&self, l: &ListEpisodes) -> Result<Vec<Episode>> {
        self.store.recent(l.session_id.as_deref(), l.limit)
    }
}

/// Added to a block when the turn's last check could not be judged.
pub const MASKED_HINT: &str = "The turn's last check had a pipe or another command after it, so \
the exit status was not the check's own, and its output showed no pass or fail summary. Rerun it \
without the pipe, or with `set -o pipefail;` in front.";

/// Why the turn's last check is not evidence, so a model that ran one after
/// its edit is not told only that it ran none.
fn last_check_detail(episodes: &[Episode]) -> Option<String> {
    let last = episodes.iter().rev().find(|e| e.kind == "verify")?;
    let class = last.verify_class.as_deref().unwrap_or("check");
    match Outcome::parse(&last.outcome)? {
        Outcome::Fail => Some(match last.exit_code {
            Some(code) => format!("The turn's last check ({class}) failed with exit {code}."),
            None => format!("The turn's last check ({class}) failed."),
        }),
        Outcome::Unknown if exit_status_masked(&last.summary) => Some(MASKED_HINT.to_string()),
        _ => None,
    }
}

fn turn_event(e: &Episode) -> TurnEvent {
    match e.kind.as_str() {
        // An edit whose outcome is unknown may have landed: it still needs
        // evidence.
        "edit" if e.outcome == "ok" || e.outcome == "unknown" => TurnEvent::CodeEdit,
        "verify" => TurnEvent::Verification {
            ok: e.outcome == "ok",
        },
        _ => TurnEvent::Other,
    }
}

/// The command for Bash, the path for edits, bounded JSON otherwise. Edit
/// contents are never stored.
fn summarize(tool: &str, input: &Value) -> String {
    let field = |k: &str| input.get(k).and_then(Value::as_str);
    let s = match tool {
        "Bash" => field("command").map(str::to_string),
        PATCH_TOOL => field("command").map(|p| codex::patch_paths(p).join(" ")),
        _ => field("file_path")
            .or_else(|| field("notebook_path"))
            .map(str::to_string),
    };
    truncate(&s.unwrap_or_else(|| input.to_string()), SUMMARY_CHARS)
}

/// First word of a Bash command, as the class for non-verification calls.
fn program_of(input: &Value) -> String {
    input
        .get("command")
        .and_then(Value::as_str)
        .and_then(|c| c.split_whitespace().next())
        .unwrap_or("?")
        .to_string()
}

fn tail_chars(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    s.chars().skip(n - max).collect()
}

fn read_tail(path: &Path, max_bytes: u64) -> Result<String> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(max_bytes)))?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    fn service(cfg: PredictionConfig) -> (tempfile::TempDir, EpisodeService) {
        let dir = tempfile::tempdir().unwrap();
        let store = EpisodeStore::open(&dir.path().join("state.db")).unwrap();
        (dir, EpisodeService::new(Arc::new(store), cfg))
    }

    fn ended(id: &str, tool: &str, input: Value, outcome: &str, output: &str) -> ToolEnded {
        ToolEnded {
            session_id: "s1".into(),
            prompt_id: Some("p1".into()),
            tool_use_id: id.into(),
            tool_name: tool.into(),
            tool_input: input,
            outcome: outcome.into(),
            exit_code: (outcome == "fail").then_some(1),
            output_tail: output.into(),
            duration_ms: Some(3),
            cwd: None,
            transcript_path: None,
            host: None,
        }
    }

    fn stop(s: &EpisodeService, active: bool) -> Option<String> {
        s.stop(&StopRequested {
            session_id: "s1".into(),
            prompt_id: Some("p1".into()),
            stop_hook_active: active,
            last_message: None,
        })
        .unwrap()
        .block_reason
    }

    #[test]
    fn a_piped_check_is_judged_by_its_output() {
        let (_d, s) = service(PredictionConfig::default());
        let piped = json!({"command": "cargo test 2>&1 | tail -3"});
        s.tool_ended(ended("a", "Edit", json!({"file_path": "x.rs"}), "ok", ""))
            .unwrap();
        // `tail` exits 0 although a test failed.
        s.tool_ended(ended(
            "b",
            "Bash",
            piped.clone(),
            "ok",
            "test result: FAILED. 3 passed; 1 failed",
        ))
        .unwrap();
        let reason = stop(&s, false).expect("a failed check is not evidence");
        assert!(
            reason.ends_with("The turn's last check (cargo test) failed."),
            "{reason}"
        );
        // No summary in the output: unknown, with a way out.
        s.tool_ended(ended("c", "Bash", piped.clone(), "ok", "Compiling x"))
            .unwrap();
        let reason = stop(&s, false).expect("an unjudged check is not evidence");
        assert!(reason.ends_with(MASKED_HINT), "{reason}");
        s.tool_ended(ended("d", "Bash", piped, "ok", "test result: ok. 4 passed"))
            .unwrap();
        assert_eq!(stop(&s, false), None);
        let outcomes: Vec<String> = s
            .list(&ListEpisodes {
                session_id: Some("s1".into()),
                limit: 10,
            })
            .unwrap()
            .into_iter()
            .map(|e| format!("{} {} {:?}", e.id, e.outcome, e.exit_code))
            .collect();
        assert!(
            outcomes.contains(&"b fail None".to_string()),
            "{outcomes:?}"
        );
        assert!(
            outcomes.contains(&"c unknown None".to_string()),
            "{outcomes:?}"
        );
    }

    #[test]
    fn masked_checks_off_trusts_the_exit_status() {
        let (_d, s) = service(PredictionConfig {
            masked_checks: false,
            ..PredictionConfig::default()
        });
        s.tool_ended(ended("a", "Edit", json!({"file_path": "x.rs"}), "ok", ""))
            .unwrap();
        s.tool_ended(ended(
            "b",
            "Bash",
            json!({"command": "cargo test | tail -3"}),
            "ok",
            "test result: FAILED. 1 failed",
        ))
        .unwrap();
        assert_eq!(stop(&s, false), None);
    }

    #[test]
    fn gate_blocks_until_a_check_passes_after_the_last_edit() {
        let (_d, s) = service(PredictionConfig::default());
        s.tool_ended(ended("a", "Edit", json!({"file_path": "x.rs"}), "ok", ""))
            .unwrap();
        assert!(stop(&s, false).is_some());
        assert!(stop(&s, true).is_none(), "loop guard");
        s.tool_ended(ended(
            "b",
            "Bash",
            json!({"command": "cargo test"}),
            "fail",
            "1 failed",
        ))
        .unwrap();
        assert!(stop(&s, false).is_some(), "failed check is not evidence");
        s.tool_ended(ended(
            "c",
            "Bash",
            json!({"command": "rtk cargo test"}),
            "ok",
            "3 passed",
        ))
        .unwrap();
        assert!(stop(&s, false).is_none());
    }

    #[test]
    fn gate_and_episodes_respect_their_flags() {
        let (_d, s) = service(PredictionConfig {
            evidence_gate: false,
            ..PredictionConfig::default()
        });
        s.tool_ended(ended("a", "Edit", json!({"file_path": "x.rs"}), "ok", ""))
            .unwrap();
        assert!(stop(&s, false).is_none());

        let (_d, s) = service(PredictionConfig {
            episodes: false,
            ..PredictionConfig::default()
        });
        s.tool_ended(ended("a", "Edit", json!({"file_path": "x.rs"}), "ok", ""))
            .unwrap();
        assert!(s
            .list(&ListEpisodes {
                session_id: None,
                limit: 10
            })
            .unwrap()
            .is_empty());
        assert!(s
            .session_start(&SessionStarted {
                session_id: "s1".into(),
                cwd: None
            })
            .context
            .is_none());
    }

    fn transcript_with(dir: &Path, lines: &[Value]) -> String {
        let p = dir.join("t.jsonl");
        let mut f = File::create(&p).unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
        p.display().to_string()
    }

    #[test]
    fn wrong_predictions_produce_context_then_investigation_mode() {
        let (d, s) = service(PredictionConfig::default());
        let mut lines = Vec::new();
        for i in 0..3 {
            lines.push(json!({"type": "assistant", "message": {"content": [
                {"type": "text", "text": "predict: all tests pass"},
                {"type": "tool_use", "id": format!("t{i}"), "name": "Bash"}]}}));
        }
        let path = transcript_with(d.path(), &lines);
        let mut contexts = Vec::new();
        for i in 0..3 {
            let mut t = ended(
                &format!("t{i}"),
                "Bash",
                json!({"command": "cargo test"}),
                "fail",
                "2 failed",
            );
            t.transcript_path = Some(path.clone());
            contexts.push(s.tool_ended(t).unwrap().context.unwrap());
        }
        assert!(
            contexts[0].starts_with("noesis prediction error: predicted success, observed exit 1")
        );
        assert!(contexts[2].contains("3 prediction errors in a row on `cargo test`"));
        let eps = s
            .list(&ListEpisodes {
                session_id: Some("s1".into()),
                limit: 1,
            })
            .unwrap();
        assert_eq!(eps[0].prediction.as_deref(), Some("all tests pass"));
        assert_eq!(eps[0].verdict.as_deref(), Some("mismatch"));
    }

    #[test]
    fn correct_or_missing_predictions_add_no_context() {
        let (d, s) = service(PredictionConfig::default());
        let path = transcript_with(
            d.path(),
            &[
                json!({"type": "assistant", "message": {"content": [
                    {"type": "text", "text": "predict: 1 failed"},
                    {"type": "tool_use", "id": "t1", "name": "Bash"}]}}),
                json!({"type": "assistant", "message": {"content": [
                    {"type": "tool_use", "id": "t2", "name": "Bash"}]}}),
            ],
        );
        for id in ["t1", "t2"] {
            let mut t = ended(id, "Bash", json!({"command": "pytest"}), "fail", "1 failed");
            t.transcript_path = Some(path.clone());
            assert_eq!(s.tool_ended(t).unwrap().context, None, "{id}");
        }
        // A call that never shows up in the transcript gives up after retries.
        let mut t = ended("t3", "Bash", json!({"command": "pytest"}), "ok", "");
        t.transcript_path = Some(path);
        assert_eq!(s.tool_ended(t).unwrap().context, None);
    }

    #[test]
    fn edits_store_the_path_not_the_contents() {
        let (_d, s) = service(PredictionConfig::default());
        s.tool_ended(ended(
            "a",
            "Write",
            json!({"file_path": "/r/secret.rs", "content": "let key = 1;"}),
            "ok",
            "",
        ))
        .unwrap();
        let e = &s
            .list(&ListEpisodes {
                session_id: None,
                limit: 1,
            })
            .unwrap()[0];
        assert_eq!(e.summary, "/r/secret.rs");
        assert_eq!(e.kind, "edit");
    }

    #[test]
    fn codex_patches_gate_and_rollout_predictions_score() {
        let (d, s) = service(PredictionConfig::default());
        let rollout = transcript_with(
            d.path(),
            &[
                json!({"type": "response_item", "payload": {"type": "message", "role": "assistant",
                    "content": [{"type": "output_text", "text": "predict: passes"}]}}),
                json!({"type": "event_msg", "payload": {"type": "item_completed",
                    "item": {"type": "CommandExecution", "id": "exec-2", "status": "failed", "exit_code": 1}}}),
            ],
        );
        let codex = |mut t: ToolEnded| {
            t.host = Some("codex".into());
            t.transcript_path = Some(rollout.clone());
            t
        };
        let patch = json!({"command": "*** Begin Patch\n*** Update File: calc.py\n@@\n-a\n+b\n*** End Patch"});
        s.tool_ended(codex(ended("exec-1", "apply_patch", patch, "unknown", "")))
            .unwrap();
        assert!(
            stop(&s, false).is_some(),
            "a patch of unknown outcome needs evidence"
        );
        let ctx = s
            .tool_ended(codex(ended(
                "exec-2",
                "Bash",
                json!({"command": "rtk python3 -m pytest -q"}),
                "fail",
                "1 failed",
            )))
            .unwrap();
        assert!(ctx
            .context
            .unwrap()
            .contains("predicted success, observed exit 1"));
        s.tool_ended(codex(ended(
            "exec-3",
            "Bash",
            json!({"command": "rtk python3 -m pytest -q"}),
            "unknown",
            "",
        )))
        .unwrap();
        assert!(
            stop(&s, false).is_some(),
            "an unknown result is not evidence"
        );
        let eps = s
            .list(&ListEpisodes {
                session_id: Some("s1".into()),
                limit: 10,
            })
            .unwrap();
        assert_eq!(eps.last().unwrap().summary, "calc.py");
    }

    fn git_repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let ok = std::process::Command::new("sh")
            .arg("-c")
            .arg(
                "git init -q && printf 'def add(a, b):\\n    return a - b\\n' > calc.py && \
                 git add . && git -c user.email=t@t -c user.name=t commit -qm init",
            )
            .current_dir(d.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap()
            .success();
        assert!(ok);
        d
    }

    fn in_repo(mut t: ToolEnded, repo: &Path) -> ToolEnded {
        t.cwd = Some(repo.display().to_string());
        t
    }

    #[test]
    fn edits_through_bash_are_gated_and_editing_scripts_are_not_evidence() {
        let repo = git_repo();
        let (_d, s) = service(PredictionConfig::default());
        let bash = |id: &str, cmd: &str| {
            in_repo(
                ended(id, "Bash", json!({"command": cmd}), "ok", ""),
                repo.path(),
            )
        };
        s.tool_ended(bash("a", "rtk sed -n 1,20p calc.py")).unwrap();
        // The live Codex case: the fix is made by a script that is also a "run".
        std::fs::write(
            repo.path().join("calc.py"),
            "def add(a, b):\n    return a + b\n",
        )
        .unwrap();
        s.tool_ended(bash("b", "python3 -c 'fix calc.py'")).unwrap();
        assert!(
            stop(&s, false).is_some(),
            "the editing script is not its own evidence"
        );
        // Bytecode from the test run is an artifact, not a change.
        std::fs::create_dir_all(repo.path().join("__pycache__")).unwrap();
        std::fs::write(repo.path().join("__pycache__/calc.pyc"), "x").unwrap();
        s.tool_ended(bash("c", "python3 -m pytest -q")).unwrap();
        assert!(
            stop(&s, false).is_none(),
            "a check after the change verifies it"
        );
        // Seen live: committing after the check emptied `git status` and
        // counted as an edit. The fingerprint is against the turn's base.
        let ok = std::process::Command::new("sh")
            .arg("-c")
            .arg("git add -A && git -c user.email=t@t -c user.name=t commit -qm fix")
            .current_dir(repo.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap()
            .success();
        assert!(ok);
        s.tool_ended(bash("c2", "git add -A && git commit -m fix"))
            .unwrap();
        assert!(stop(&s, false).is_none(), "a commit is not an edit");
        // A Read does not need a fingerprint once the turn has a baseline.
        s.tool_ended(in_repo(
            ended("d", "Read", json!({"file_path": "calc.py"}), "ok", ""),
            repo.path(),
        ))
        .unwrap();
        let eps = s
            .list(&ListEpisodes {
                session_id: Some("s1".into()),
                limit: 10,
            })
            .unwrap();
        assert_eq!(eps[0].tree_fp, None);
        assert!(eps[1].tree_fp.is_some());
    }

    #[test]
    fn tree_changes_respect_their_flag() {
        let repo = git_repo();
        let (_d, s) = service(PredictionConfig {
            tree_changes: false,
            ..PredictionConfig::default()
        });
        s.tool_ended(in_repo(
            ended("a", "Bash", json!({"command": "ls"}), "ok", ""),
            repo.path(),
        ))
        .unwrap();
        std::fs::write(repo.path().join("calc.py"), "changed").unwrap();
        s.tool_ended(in_repo(
            ended(
                "b",
                "Bash",
                json!({"command": "sed -i x calc.py"}),
                "ok",
                "",
            ),
            repo.path(),
        ))
        .unwrap();
        assert!(stop(&s, false).is_none());
    }
}
