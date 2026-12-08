//! ReviewService (build item 5, review.md): at a turn's end, a second model
//! reads what the turn changed; on the reviewed arm its findings wake the
//! session. Also gathers `dizzi eval review`.

use std::collections::HashMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use dizzi_contracts::{Episode, Finding, ReviewOutcome, ReviewReport, ReviewRequested};
use dizzi_episodes::prompts::Prompt;
use dizzi_memory::report::edit_paths;
use dizzi_memory::surface::withheld;
use dizzi_review::brief::{instructions, wake_message, Brief};
use dizzi_review::findings::{parse, OUTPUT_SCHEMA};
use dizzi_review::report::{
    report as build, Followup, ReviewRow, ARM_REVIEWED, ARM_WITHHELD, STATUS_SKIPPED_LIMIT,
};
use dizzi_review::{eligible, fix_link, FixLink, Skip, StopFacts};

use crate::config::{FixerConfig, PredictionConfig, ReviewConfig};
use crate::episodes::turn_events;
use crate::feedback::fixer::{build_review_command, run_agent, ReviewFiles};
use crate::log;
use crate::memory_report::session_prompts;
use crate::redact::redact;
use crate::sources::worktree;
use crate::store::episodes::EpisodeStore;
use crate::store::reviews::{Claim, Finish, ReviewStore};
use crate::util::{now_secs, private_dir, write_private};

pub struct ReviewService {
    reviews: Arc<ReviewStore>,
    episodes: Arc<EpisodeStore>,
    cfg: ReviewConfig,
    prediction: PredictionConfig,
    /// Run directories go under `<home>/review/`.
    home: PathBuf,
    /// Where host transcripts are found.
    user_home: PathBuf,
}

impl ReviewService {
    pub fn new(
        reviews: Arc<ReviewStore>,
        episodes: Arc<EpisodeStore>,
        cfg: ReviewConfig,
        prediction: PredictionConfig,
        home: PathBuf,
        user_home: PathBuf,
    ) -> Self {
        Self {
            reviews,
            episodes,
            cfg,
            prediction,
            home,
            user_home,
        }
    }

    /// `review.turn`: reviews the stop's turn if it is eligible, and says
    /// whether to wake the session. Waits for the reviewer.
    pub fn turn(&self, r: &ReviewRequested) -> Result<ReviewOutcome> {
        if !self.cfg.enabled {
            return Ok(ReviewOutcome::default());
        }
        let session = r.session_id.as_str();
        let Some(prompt) = r.prompt_id.as_deref() else {
            return Ok(self.skip(session, "-", Skip::NotClaudeCode));
        };
        let episodes = self.episodes.turn(session, Some(prompt))?;
        let woken = self.reviews.woken(session)?;
        match fix_link(
            prompt,
            r.stop_hook_active,
            episodes.first().map(|e| e.ended_at),
            self.reviews.claimed(session, prompt)?,
            &woken,
        ) {
            FixLink::Link(id) => {
                self.reviews.link_fix(&id, prompt)?;
                log!("review {id}: {session} turn {prompt} is its fix turn");
                return Ok(ReviewOutcome::default());
            }
            FixLink::Linked => return Ok(self.skip(session, prompt, Skip::FixTurn)),
            FixLink::NotFix => {}
        }
        let events = turn_events(&episodes, self.prediction.tree_changes);
        let now = now_secs();
        let facts = StopFacts {
            events: &events,
            stop_hook_active: r.stop_hook_active,
            evidence_gate: self.prediction.evidence_gate,
            claude_code: true,
            fix_turn: false,
            reviews_today: self
                .reviews
                .count_started_since(now - now.rem_euclid(86_400))?,
            daily_limit: self.cfg.daily_limit,
        };
        let skip = eligible(&facts).err();
        if let Some(s) = skip.filter(|s| *s != Skip::DailyLimit) {
            return Ok(self.skip(session, prompt, s));
        }
        let Some(repo) = repo_of(&episodes, r.cwd.as_deref())? else {
            log!("review {session} turn {prompt}: skipped, not in a git repo");
            return Ok(ReviewOutcome::default());
        };
        let files = edited_files(&episodes);
        let base = episodes
            .iter()
            .find(|e| e.tree_root.as_deref() == Some(&repo.display().to_string()))
            .and_then(|e| e.tree_base.clone());
        let arm = if withheld(session, prompt, self.cfg.withhold_rate) {
            ARM_WITHHELD
        } else {
            ARM_REVIEWED
        };
        let status = match (skip, arm) {
            (Some(_), _) => STATUS_SKIPPED_LIMIT,
            (None, ARM_WITHHELD) if !self.cfg.shadow => "unrun",
            _ => "running",
        };
        let id = ReviewStore::generate_id();
        let repo_s = repo.display().to_string();
        let claimed = self.reviews.claim(&Claim {
            id: &id,
            session_id: session,
            prompt_id: prompt,
            repo: Some(&repo_s),
            arm,
            status,
            reviewer: reviewer_name(&self.cfg.reviewer),
            files: &files,
            base: base.as_deref(),
        })?;
        if !claimed {
            return Ok(self.skip(session, prompt, Skip::FixTurn));
        }
        log!("review {id}: {session} turn {prompt}, {arm}, {status}");
        if status != "running" {
            self.reviews.finish(
                &id,
                &Finish {
                    status,
                    ..Finish::default()
                },
            )?;
            return Ok(ReviewOutcome::default());
        }

        let task = self.task_of(session, &episodes, r.transcript_path.as_deref());
        let run = self.run(
            &id,
            &repo,
            &files,
            base.as_deref(),
            task,
            r.last_message.as_deref(),
        );
        let (findings, invalid) = match run {
            Ok(v) => v,
            Err(RunError { status, error }) => {
                log!("review {id} {status}: {error:#}");
                self.reviews.finish(
                    &id,
                    &Finish {
                        status,
                        error: Some(&format!("{error:#}")),
                        ..Finish::default()
                    },
                )?;
                return Ok(ReviewOutcome::default());
            }
        };
        let wake = if arm == ARM_REVIEWED {
            wake_message(
                &findings,
                self.cfg.wake_severity(),
                reviewer_name(&self.cfg.reviewer),
            )
        } else {
            None
        };
        self.reviews.finish(
            &id,
            &Finish {
                status: "done",
                findings: Some(&findings),
                invalid,
                woke: wake.is_some(),
                error: None,
            },
        )?;
        log!(
            "review {id} done: {} findings ({invalid} invalid){}",
            findings.len(),
            if wake.is_some() { ", waking" } else { "" }
        );
        Ok(ReviewOutcome { wake })
    }

    fn skip(&self, session: &str, prompt: &str, why: Skip) -> ReviewOutcome {
        log!("review {session} turn {prompt}: skipped ({why:?})");
        ReviewOutcome::default()
    }

    /// The human's prompt for the turn: the last one before its first call.
    /// Missing context makes a weaker brief, not a failed review, so a
    /// transcript that cannot be read is logged and left out.
    fn task_of(
        &self,
        session: &str,
        episodes: &[Episode],
        transcript: Option<&str>,
    ) -> Option<String> {
        let first = episodes.first()?.ended_at;
        let prompts = match transcript {
            Some(p) if Path::new(p).is_file() => {
                crate::sources::transcripts::read_tail(Path::new(p), 32 * 1024 * 1024)
                    .map(|t| dizzi_episodes::prompts::prompts(&t))
            }
            _ => session_prompts(&self.episodes, &self.user_home, session),
        };
        match prompts {
            Ok(ps) => ps.into_iter().rev().find(|p| p.at <= first).map(|p| p.text),
            Err(e) => {
                log!("review {session}: could not read the task: {e:#}");
                None
            }
        }
    }

    fn run(
        &self,
        id: &str,
        repo: &Path,
        files: &[String],
        base: Option<&str>,
        task: Option<String>,
        last_message: Option<&str>,
    ) -> Result<(Vec<Finding>, u64), RunError> {
        let failed = |error: anyhow::Error| RunError {
            status: "failed",
            error,
        };
        let dir = self.home.join("review").join(id);
        fs::create_dir_all(&dir)
            .and_then(|()| private_dir(&dir))
            .with_context(|| format!("create {}", dir.display()))
            .map_err(failed)?;
        let (instr, schema, result, log_path) = (
            dir.join("instructions.md"),
            dir.join("schema.json"),
            dir.join("answer.json"),
            dir.join("agent.log"),
        );
        let rel: Vec<String> = files
            .iter()
            .map(|f| {
                Path::new(f)
                    .strip_prefix(repo)
                    .map_or_else(|_| f.clone(), |p| p.display().to_string())
            })
            .collect();
        // Session text goes to a model: redact it first (D8).
        let task = task.map(|t| redact(&t).0);
        let last = last_message.map(|m| redact(m).0);
        let prompt = instructions(&Brief {
            task: task.as_deref(),
            final_message: last.as_deref(),
            files: &rel,
            base,
            schema_path: &schema.display().to_string(),
        });
        write_private(&schema, OUTPUT_SCHEMA)
            .and_then(|()| write_private(&instr, &prompt))
            .context("write the review brief")
            .map_err(failed)?;
        let files = ReviewFiles {
            instructions: &instr,
            schema: &schema,
            result: &result,
        };
        let (cmd, answer_on_stdout) =
            build_review_command(&self.cfg.reviewer, repo, &prompt, &files, "DIZZI_REVIEW")
                .map_err(failed)?;
        let open = |p: &Path| File::create(p).with_context(|| format!("create {}", p.display()));
        let log_file = open(&log_path).map_err(failed)?;
        let stdout = if answer_on_stdout {
            open(&result).map_err(failed)?
        } else {
            log_file.try_clone().context("log file").map_err(failed)?
        };
        let run = run_agent(
            cmd,
            stdout,
            log_file,
            &log_path,
            Duration::from_secs(self.cfg.timeout_secs),
        )
        .map_err(failed)?;
        if run.timed_out {
            return Err(RunError {
                status: "timed-out",
                error: anyhow!(
                    "the reviewer timed out after {}s (log: {})",
                    self.cfg.timeout_secs,
                    log_path.display()
                ),
            });
        }
        if !run.success {
            return Err(failed(anyhow!(
                "the reviewer exited {} (log: {})",
                run.exit,
                log_path.display()
            )));
        }
        let text = fs::read_to_string(&result)
            .with_context(|| format!("read the reviewer's answer {}", result.display()))
            .map_err(failed)?;
        let parsed = parse(&text)
            .map_err(|e| failed(anyhow!("invalid answer ({e}); see {}", result.display())))?;
        Ok((parsed.findings, parsed.invalid))
    }

    /// `review.report`: reviews started at or after `since`, and what
    /// followed each.
    pub fn report(&self, since: i64) -> Result<ReviewReport> {
        let stored = self.reviews.since(since)?;
        let mut prompts_of: HashMap<String, Vec<Prompt>> = HashMap::new();
        let mut rows = Vec::with_capacity(stored.len());
        for s in stored {
            let session = s.row.session_id.clone();
            if !prompts_of.contains_key(&session) {
                let ps = session_prompts(&self.episodes, &self.user_home, &session)?;
                prompts_of.insert(session.clone(), ps);
            }
            let next = prompts_of[&session]
                .iter()
                .find(|p| p.at >= s.row.started_at)
                .cloned();
            let next_turn_edits = match &next {
                Some(p) => Some(self.next_turn_edits(&s.row, &s.prompt_id, p.at)?),
                None => None,
            };
            let fix_edited = match &s.row.fix_prompt_id {
                Some(fix) => Some(
                    self.episodes
                        .turn(&session, Some(fix))?
                        .iter()
                        .any(|e| e.kind == "edit"),
                ),
                None => None,
            };
            rows.push((
                s.row,
                Followup {
                    next_prompt: next.map(|p| p.text),
                    next_turn_edits,
                    fix_edited,
                },
            ));
        }
        Ok(build(&rows, self.cfg.wake_severity()))
    }

    /// Paths edited by the first human turn after `at`: neither the
    /// reviewed turn nor its fix turn.
    fn next_turn_edits(&self, row: &ReviewRow, prompt: &str, at: i64) -> Result<Vec<String>> {
        let later = self.episodes.session_after(&row.session_id, at)?;
        let skip = |p: &Option<String>| {
            p.as_deref() == Some(prompt) || p.is_some() && *p == row.fix_prompt_id
        };
        let Some(next) = later.iter().find(|e| !skip(&e.prompt_id)) else {
            return Ok(Vec::new());
        };
        Ok(edited_files(
            &later
                .iter()
                .filter(|e| e.prompt_id == next.prompt_id)
                .cloned()
                .collect::<Vec<_>>(),
        ))
    }
}

struct RunError {
    status: &'static str,
    error: anyhow::Error,
}

fn reviewer_name(cfg: &FixerConfig) -> &'static str {
    match cfg {
        FixerConfig::Codex { .. } => "codex",
        FixerConfig::Claude { .. } => "claude",
        FixerConfig::Dizzi { .. } => "dizzi",
        FixerConfig::Auto => "auto",
        FixerConfig::Command { .. } => "command",
    }
}

/// Paths the turn's edit calls name, first seen first.
fn edited_files(episodes: &[Episode]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for e in episodes.iter().filter(|e| e.kind == "edit") {
        for p in edit_paths(&e.summary) {
            if !out.iter().any(|o| o == p) {
                out.push(p.to_string());
            }
        }
    }
    out
}

/// The repo the turn worked in: the last fingerprinted one, else the
/// stop's working directory.
fn repo_of(episodes: &[Episode], cwd: Option<&str>) -> Result<Option<PathBuf>> {
    if let Some(root) = episodes.iter().rev().find_map(|e| e.tree_root.as_deref()) {
        return Ok(Some(PathBuf::from(root)));
    }
    match cwd {
        Some(c) => worktree::repo_root(Path::new(c)),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use dizzi_contracts::ToolEnded;
    use serde_json::json;

    use super::*;
    use crate::episodes::EpisodeService;

    const ANSWER: &str = r#"{"findings": [
        {"severity": "P1", "file": "src/lib.rs", "line": 1, "summary": "Returns before saving.", "failure_scenario": "A restart loses the write."},
        {"severity": "P3", "file": "src/lib.rs", "line": null, "summary": "Minor.", "failure_scenario": "Rare."}
    ]}"#;

    struct Fixture {
        _dir: tempfile::TempDir,
        repo: PathBuf,
        episodes: EpisodeService,
        svc: ReviewService,
        store: Arc<ReviewStore>,
    }

    /// A reviewer that writes `answer` (or runs `script`) via the command
    /// adapter, in a scratch git repo.
    fn fixture(script: &str, cfg: ReviewConfig) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(repo.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
        let ok = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap();
        assert!(ok.success());
        let repo = fs::canonicalize(&repo).unwrap();
        let db = dir.path().join("state.db");
        let ep_store = Arc::new(EpisodeStore::open(&db).unwrap());
        let prediction = PredictionConfig {
            predictions: false,
            tree_changes: false,
            ..PredictionConfig::default()
        };
        let store = Arc::new(ReviewStore::open(&db).unwrap());
        let svc = ReviewService::new(
            store.clone(),
            ep_store.clone(),
            ReviewConfig {
                reviewer: FixerConfig::Command {
                    argv: vec!["sh".into(), "-c".into(), script.into()],
                },
                ..cfg
            },
            prediction.clone(),
            dir.path().join("home"),
            dir.path().to_path_buf(),
        );
        Fixture {
            repo,
            episodes: EpisodeService::new(ep_store, prediction),
            svc,
            store,
            _dir: dir,
        }
    }

    fn writes(answer: &str) -> String {
        format!("cat > \"$DIZZI_REVIEW_RESULT\" <<'EOF'\n{answer}\nEOF")
    }

    fn reviewed() -> ReviewConfig {
        ReviewConfig {
            withhold_rate: 0.0,
            ..ReviewConfig::default()
        }
    }

    impl Fixture {
        fn call(&self, prompt: &str, n: &str, tool: &str, input: serde_json::Value) {
            self.episodes
                .tool_ended(ToolEnded {
                    session_id: "s".into(),
                    prompt_id: Some(prompt.into()),
                    tool_use_id: format!("{prompt}-{n}"),
                    tool_name: tool.into(),
                    tool_input: input,
                    outcome: "ok".into(),
                    exit_code: Some(0),
                    output_tail: "test result: ok".into(),
                    duration_ms: None,
                    cwd: Some(self.repo.display().to_string()),
                    transcript_path: None,
                    host: None,
                })
                .unwrap();
        }

        fn edit(&self, prompt: &str, n: &str) {
            let path = self.repo.join("src/lib.rs").display().to_string();
            self.call(prompt, n, "Edit", json!({ "file_path": path }));
        }

        fn check(&self, prompt: &str, n: &str) {
            self.call(prompt, n, "Bash", json!({ "command": "cargo test" }));
        }

        fn stop(&self, prompt: Option<&str>, active: bool) -> Option<String> {
            self.svc
                .turn(&ReviewRequested {
                    session_id: "s".into(),
                    prompt_id: prompt.map(str::to_string),
                    stop_hook_active: active,
                    last_message: Some("Done, tests pass.".into()),
                    cwd: Some(self.repo.display().to_string()),
                    transcript_path: None,
                })
                .unwrap()
                .wake
        }

        fn statuses(&self) -> Vec<(String, String)> {
            self.store
                .since(0)
                .unwrap()
                .into_iter()
                .map(|s| (s.row.arm, s.row.status))
                .collect()
        }
    }

    #[test]
    fn a_reviewed_turn_wakes_and_its_fix_turn_is_linked_not_reviewed() {
        let f = fixture(&writes(ANSWER), reviewed());
        f.edit("p1", "1");
        f.check("p1", "2");
        let wake = f.stop(Some("p1"), false).expect("wakes");
        assert!(
            wake.contains("[P1] src/lib.rs:1: Returns before saving."),
            "{wake}"
        );
        assert!(!wake.contains("Minor."), "{wake}");
        // A second stop of the same turn is not reviewed again, nor taken
        // for its own fix turn.
        assert_eq!(f.stop(Some("p1"), true), None);
        assert_eq!(f.store.since(0).unwrap()[0].row.fix_prompt_id, None);

        // The woken continuation: a new prompt id, stop_hook_active.
        f.edit("fix", "1");
        f.check("fix", "2");
        assert_eq!(f.stop(Some("fix"), true), None);
        assert_eq!(f.stop(Some("fix"), true), None);
        let stored = f.store.since(0).unwrap();
        assert_eq!(stored.len(), 1, "the fix turn is never claimed");
        let row = &stored[0].row;
        assert_eq!((row.status.as_str(), row.woke), ("done", true));
        assert_eq!(row.fix_prompt_id.as_deref(), Some("fix"));
        assert_eq!(
            row.files,
            vec![f.repo.join("src/lib.rs").display().to_string()]
        );

        let r = f.svc.report(0).unwrap();
        assert_eq!((r.reviewed.turns, r.reviewed.wake_worthy), (1, 1));
        assert_eq!((r.woke, r.fix_linked, r.fix_changed_code), (1, 1, 1));
        let brief = fs::read_to_string(
            f.svc
                .home
                .join("review")
                .join(&stored[0].id)
                .join("instructions.md"),
        )
        .unwrap();
        assert!(
            brief.contains("- src/lib.rs") && brief.contains("Done, tests pass."),
            "{brief}"
        );
    }

    #[test]
    fn withheld_turns_are_reviewed_in_shadow_or_left_unrun() {
        let all_withheld = ReviewConfig {
            withhold_rate: 1.0,
            ..ReviewConfig::default()
        };
        let f = fixture(&writes(ANSWER), all_withheld.clone());
        f.edit("p1", "1");
        f.check("p1", "2");
        assert_eq!(f.stop(Some("p1"), false), None);
        let row = &f.store.since(0).unwrap()[0].row;
        assert_eq!(
            (row.arm.as_str(), row.status.as_str()),
            ("withheld", "done")
        );
        assert_eq!((row.findings.len(), row.woke), (2, false));

        // Shadow off: the reviewer must not run (this one would fail).
        let f = fixture(
            "exit 1",
            ReviewConfig {
                shadow: false,
                ..all_withheld
            },
        );
        f.edit("p1", "1");
        f.check("p1", "2");
        assert_eq!(f.stop(Some("p1"), false), None);
        assert_eq!(f.statuses(), vec![("withheld".into(), "unrun".into())]);
    }

    #[test]
    fn ineligible_stops_are_not_claimed() {
        let f = fixture(&writes(ANSWER), reviewed());
        // No edits.
        f.check("p0", "1");
        assert_eq!(f.stop(Some("p0"), false), None);
        // Gate blocks: unverified edit. Reviewed at the stop after the block.
        f.edit("p1", "1");
        assert_eq!(f.stop(Some("p1"), false), None);
        assert!(f.statuses().is_empty());
        assert!(f.stop(Some("p1"), true).is_some());
        // Codex sends no prompt id.
        assert_eq!(f.stop(None, false), None);
        assert_eq!(f.statuses().len(), 1);
    }

    #[test]
    fn reviewer_failures_are_recorded_and_never_wake() {
        for (script, status, timeout) in [
            ("exit 3".to_string(), "failed", 30),
            (writes("not json"), "failed", 30),
            ("sleep 5".to_string(), "timed-out", 1),
        ] {
            let f = fixture(
                &script,
                ReviewConfig {
                    timeout_secs: timeout,
                    ..reviewed()
                },
            );
            f.edit("p1", "1");
            f.check("p1", "2");
            assert_eq!(f.stop(Some("p1"), false), None, "{script}");
            assert_eq!(
                f.statuses(),
                vec![("reviewed".into(), status.into())],
                "{script}"
            );
        }
    }

    #[test]
    fn the_daily_limit_records_a_skip() {
        let f = fixture(
            "exit 1",
            ReviewConfig {
                daily_limit: 0,
                ..reviewed()
            },
        );
        f.edit("p1", "1");
        f.check("p1", "2");
        assert_eq!(f.stop(Some("p1"), false), None);
        assert_eq!(
            f.statuses(),
            vec![("reviewed".into(), "skipped-limit".into())]
        );
        let r = f.svc.report(0).unwrap();
        assert_eq!((r.skipped_limit, r.reviewed.turns), (1, 0));
    }

    #[test]
    fn disabled_does_nothing() {
        let f = fixture(
            &writes(ANSWER),
            ReviewConfig {
                enabled: false,
                ..reviewed()
            },
        );
        f.edit("p1", "1");
        f.check("p1", "2");
        assert_eq!(f.stop(Some("p1"), false), None);
        assert!(f.statuses().is_empty());
    }
}
