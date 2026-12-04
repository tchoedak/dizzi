//! FeedbackDispatchOrchestrator: turns `new` notes into fixer runs on isolated
//! branches and closes the loop on the note (inspiration 18.2, 18.3).
//!
//! Every failure ends in `needs-human` with the reason. A note is never left
//! looking `working` after its run finishes.

use std::collections::BTreeMap;
use std::fs;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result};
use dizzi_contracts::{FeedbackNote, FeedbackStatus, StatusUpdate};
use serde::Deserialize;

use super::brief::{build_brief, fixer_prompt, pr_title, slug, BriefInput};
use super::fixer::{build_command, run_fixer, FixerEnv};
use super::git::GitWorktreeAdapter;
use super::leak::{added_lines, decide, verbatim_candidates, LeakVerdict};
use super::{BRIEF_FILE, FIXER_DIR, FIXER_LOG_FILE, FIXER_RESULT_FILE, SNAPSHOT_FILE};
use crate::config::Config;
use crate::log;
use crate::redact::redact;
use crate::store::feedback::FeedbackStore;
use crate::util::{private_dir, write_private};

const REMOTE: &str = "origin";
const SAFETY_PATHS: &[&str] = &["crates/dizzi-reflex"];

#[derive(Debug, Deserialize)]
struct FixerResult {
    status: String,
    reply: String,
}

#[derive(Debug)]
pub struct Outcome {
    pub status: FeedbackStatus,
    pub reply: String,
    pub branch: Option<String>,
    pub pr_url: Option<String>,
}

impl Outcome {
    fn needs_human(reply: impl Into<String>, branch: Option<String>) -> Self {
        Outcome {
            status: FeedbackStatus::NeedsHuman,
            reply: reply.into(),
            branch,
            pr_url: None,
        }
    }
}

pub struct FeedbackDispatchOrchestrator {
    store: Arc<FeedbackStore>,
    cfg: Config,
    git: GitWorktreeAdapter,
}

/// Starts the dispatcher thread. Send `()` to wake it after new notes arrive.
/// Runs fixers on `repo`, the dizzi checkout from config.
pub fn spawn(
    store: Arc<FeedbackStore>,
    cfg: Config,
    repo: PathBuf,
) -> (Sender<()>, JoinHandle<()>) {
    let (tx, rx) = mpsc::channel();
    let d = FeedbackDispatchOrchestrator {
        git: GitWorktreeAdapter::new(repo),
        store,
        cfg,
    };
    let handle = thread::Builder::new()
        .name("feedback-dispatch".into())
        .spawn(move || d.run(rx))
        .expect("spawn feedback dispatcher thread");
    (tx, handle)
}

/// Marks notes interrupted by a previous crash. Call once at startup.
pub fn recover_interrupted(store: &FeedbackStore) -> Result<usize> {
    let stuck = store.with_status(FeedbackStatus::Working)?;
    for n in &stuck {
        store.update(
            &StatusUpdate {
                id: n.id.clone(),
                status: FeedbackStatus::NeedsHuman,
                reply: Some(
                    "dizzid stopped while this note was being worked; the worktree may hold \
                     partial work. Set status to `new` to retry."
                        .into(),
                ),
                branch: None,
            },
            None,
        )?;
    }
    Ok(stuck.len())
}

impl FeedbackDispatchOrchestrator {
    fn run(self, rx: Receiver<()>) {
        while rx.recv().is_ok() {
            thread::sleep(Duration::from_secs(self.cfg.debounce_secs));
            while rx.try_recv().is_ok() {} // coalesce wakes from the debounce window
            if let Err(e) = self.dispatch_pending() {
                log!("dispatch error: {e:#}");
            }
        }
        log!("dispatcher channel closed; stopping");
    }

    fn dispatch_pending(&self) -> Result<()> {
        let pending = self.store.with_status(FeedbackStatus::New)?;
        let mut groups: BTreeMap<String, Vec<FeedbackNote>> = BTreeMap::new();
        for n in pending {
            groups.entry(n.anchor.group_key()).or_default().push(n);
        }
        for (_, group) in groups {
            self.run_group_guarded(&group);
        }
        Ok(())
    }

    fn run_group_guarded(&self, group: &[FeedbackNote]) {
        let lead = &group[0].id;
        log!("dispatching {} note(s), lead {lead}", group.len());
        let outcome = match panic::catch_unwind(AssertUnwindSafe(|| self.run_group(group))) {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => Outcome::needs_human(format!("dispatch failed: {e:#}"), None),
            Err(_) => Outcome::needs_human("dispatch panicked; see dizzid log", None),
        };
        log!("{lead} -> {}", outcome.status.as_str());
        for n in group {
            let res = self.store.update(
                &StatusUpdate {
                    id: n.id.clone(),
                    status: outcome.status,
                    reply: Some(outcome.reply.clone()),
                    branch: outcome.branch.clone(),
                },
                outcome.pr_url.as_deref(),
            );
            if let Err(e) = res {
                log!("failed to record outcome for {}: {e:#}", n.id);
            }
        }
    }

    fn set_working(&self, group: &[FeedbackNote], branch: &str) -> Result<()> {
        for n in group {
            self.store.update(
                &StatusUpdate {
                    id: n.id.clone(),
                    status: FeedbackStatus::Working,
                    reply: None,
                    branch: Some(branch.to_string()),
                },
                None,
            )?;
        }
        Ok(())
    }

    fn run_group(&self, group: &[FeedbackNote]) -> Result<Outcome> {
        let lead = &group[0];
        let branch = format!("feedback/{}-{}", lead.id, slug(&lead.comment));
        self.set_working(group, &branch)?;

        // 1. Brief: anchored events (redacted) + feedback + other open notes.
        let mut events = String::new();
        for n in group {
            let snap = self.store.note_dir(&n.id)?.join(SNAPSHOT_FILE);
            match fs::read_to_string(&snap) {
                Ok(text) => {
                    events.push_str(&format!("### Events anchored by {}\n\n{text}\n", n.id))
                }
                // Unanchored notes have no snapshot.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("read {}", snap.display())),
            }
        }
        let (events, redactions) = redact(&events);
        let ids: Vec<&str> = group.iter().map(|n| n.id.as_str()).collect();
        let open: Vec<FeedbackNote> = self
            .store
            .list(false)?
            .into_iter()
            .filter(|n| !ids.contains(&n.id.as_str()))
            .collect();
        let brief = build_brief(&BriefInput {
            notes: group,
            events: &events,
            open_notes: &open,
            dizzi_version: env!("CARGO_PKG_VERSION"),
        });
        let note_dir = self.store.note_dir(&lead.id)?;
        write_private(&note_dir.join(BRIEF_FILE), &brief)?;

        // 2. Worktree on a fresh branch from the base.
        let use_remote = self.cfg.push && self.git.has_remote(REMOTE)?;
        let base_ref = if use_remote {
            self.git.fetch(REMOTE, &self.cfg.base_branch)?;
            format!("{REMOTE}/{}", self.cfg.base_branch)
        } else {
            self.cfg.base_branch.clone()
        };
        private_dir(&self.cfg.worktrees_dir)?;
        let wt = self.cfg.worktrees_dir.join(&lead.id);
        self.git.add_worktree(&wt, &branch, &base_ref)?;
        let fixer_dir = wt.join(FIXER_DIR);
        fs::create_dir_all(&fixer_dir)?;
        fs::write(fixer_dir.join(".gitignore"), "*\n")?;
        let brief_in_wt = fixer_dir.join(BRIEF_FILE);
        write_private(&brief_in_wt, &brief)?;
        let result_path = fixer_dir.join(FIXER_RESULT_FILE);

        // 3. Fixer run.
        let prompt = fixer_prompt(
            &format!("{FIXER_DIR}/{BRIEF_FILE}"),
            &format!("{FIXER_DIR}/{FIXER_RESULT_FILE}"),
            &branch,
        );
        let cmd = build_command(
            &self.cfg.fixer,
            &wt,
            &prompt,
            &FixerEnv {
                note_id: &lead.id,
                brief_path: &brief_in_wt,
                result_path: &result_path,
                git_dir: &self.git.repo().join(".git"),
            },
        )?;
        let log_path = note_dir.join(FIXER_LOG_FILE);
        let run = run_fixer(
            cmd,
            &log_path,
            Duration::from_secs(self.cfg.fixer_timeout_secs),
        )?;
        let keep = Some(branch.clone());
        if run.timed_out {
            return Ok(Outcome::needs_human(
                format!(
                    "fixer timed out after {}s. Log: {}. Worktree: {}",
                    self.cfg.fixer_timeout_secs,
                    run.log_path.display(),
                    wt.display()
                ),
                keep,
            ));
        }
        let result = match read_result(&result_path) {
            Ok(r) => r,
            Err(e) => {
                return Ok(Outcome::needs_human(
                    format!(
                        "fixer exited ({}) without a usable result: {e:#}. Log: {}",
                        run.exit,
                        run.log_path.display()
                    ),
                    keep,
                ))
            }
        };
        let Some(fixer_status) = FeedbackStatus::parse(&result.status).filter(|s| s.is_terminal())
        else {
            return Ok(Outcome::needs_human(
                format!(
                    "fixer reported invalid status {:?}: {}",
                    result.status, result.reply
                ),
                keep,
            ));
        };
        let mut reply = result.reply.clone();
        if !run.success {
            reply.push_str(&format!("\n\n(fixer process exited {})", run.exit));
        }
        if redactions > 0 {
            reply.push_str(&format!(
                "\n\n({redactions} secret(s) were redacted from the brief.)"
            ));
        }

        // 4. Verify what the fixer left behind.
        let dirty = self.git.dirty_paths(&wt)?;
        if !dirty.is_empty() {
            return Ok(Outcome::needs_human(
                format!(
                    "fixer left uncommitted changes in {}: {}. Fixer reply: {reply}",
                    wt.display(),
                    dirty.join(", ")
                ),
                keep,
            ));
        }
        let ahead = self.git.commits_ahead(&wt, &base_ref)?;
        if ahead == 0 {
            if fixer_status == FeedbackStatus::Resolved {
                return Ok(Outcome::needs_human(
                    format!("fixer reported resolved but made no commits. Fixer reply: {reply}"),
                    None,
                ));
            }
            return Ok(Outcome {
                status: fixer_status,
                reply,
                branch: None,
                pr_url: None,
            });
        }

        // 5. Leak gate over everything that would leave the machine.
        let outgoing = format!(
            "{}\n{}\n{}",
            added_lines(&self.git.diff(&wt, &base_ref)?),
            self.git.commit_messages(&wt, &base_ref)?,
            reply
        );
        let mut hits = Vec::new();
        for span in verbatim_candidates(&outgoing, &events) {
            if !self.git.text_in_tree(&wt, &base_ref, &span)? {
                hits.push(span);
            }
        }
        if let LeakVerdict::Deny { reasons } = decide(&hits, &outgoing) {
            return Ok(Outcome::needs_human(
                format!(
                    "leak gate blocked the push ({} finding(s)): {}. Branch kept local in {}. \
                     Fixer reply: {reply}",
                    reasons.len(),
                    reasons.join("; "),
                    wt.display()
                ),
                keep,
            ));
        }

        // 6. Ship.
        if !use_remote {
            reply.push_str(&format!(
                "\n\n(push disabled or no `{REMOTE}` remote: branch `{branch}` is local, worktree {})",
                wt.display()
            ));
            return Ok(Outcome {
                status: fixer_status,
                reply,
                branch: keep,
                pr_url: None,
            });
        }
        self.git.push(&wt, REMOTE, &branch)?;
        let mut pr_url = None;
        if self.cfg.draft_pr {
            let touches_safety = self
                .git
                .changed_files(&wt, &base_ref)?
                .iter()
                .any(|f| SAFETY_PATHS.iter().any(|p| f.starts_with(p)));
            let title = pr_title(&lead.id, &lead.comment);
            let body = pr_body(group, &reply, touches_safety);
            match self
                .git
                .create_draft_pr(&wt, &self.cfg.base_branch, &branch, &title, &body)
            {
                Ok(url) => pr_url = Some(url),
                Err(e) => reply.push_str(&format!("\n\n(draft PR not created: {e:#})")),
            }
        }
        Ok(Outcome {
            status: fixer_status,
            reply,
            branch: keep,
            pr_url,
        })
    }
}

fn read_result(path: &Path) -> Result<FixerResult> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))
}

fn pr_body(group: &[FeedbackNote], reply: &str, touches_safety: bool) -> String {
    let mut body = String::new();
    if touches_safety {
        body.push_str(
            "> **safety**: this change touches safety code (dizzi-reflex). Review with care.\n\n",
        );
    }
    body.push_str("## Feedback\n\n");
    for n in group {
        body.push_str(&format!("- `{}`: {}\n", n.id, n.comment));
    }
    body.push_str("\n## Fixer report\n\n");
    body.push_str(reply);
    body.push_str("\n\n_Opened by the Dizzi feedback loop. Session content stayed local._\n");
    body
}

/// Path helper used by the server when snapshotting at create time.
pub fn snapshot_path(store: &FeedbackStore, id: &str) -> Result<PathBuf> {
    Ok(store.note_dir(id)?.join(SNAPSHOT_FILE))
}
