//! SleepOrchestrator (build item 2, slices 2 and 3; inspiration 3.1-3.5,
//! 4.4): consolidates recent sessions into memories offline and reshapes
//! the memories already there.
//!
//! One run:
//! 1. Gathers, per repo, the episodes, gate stops, the human's prompts,
//!    feedback notes and the memories shown since the last run.
//! 2. For every repo worked in since then, runs due verifiers (spaced) and
//!    downscales weights, so the model sees current states.
//! 3. Asks a read-only headless agent, per repo, for new memories,
//!    judgments of the shown ones and revisions of its own.
//! 4. Checks every item, applies what passes, archives memories that fell
//!    too weak, and writes the whole run in one transaction.
//! 5. Delivers a memory diff to agent-inbox.
//!
//! The rules live in `noesis-memory`; this module does the IO.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use noesis_contracts::{
    DroppedProposal, JudgedSurfacing, Memory, MemoryChange, MemoryReport, MemoryReportRequest,
    MemoryRevision, SleepRepoResult, SleepReport, SleepRequest, StopRecord,
};
use noesis_episodes::prompts::{format_utc, prompts};
use noesis_memory::diff;
use noesis_memory::digest::{
    render as render_digest, Block, Note, RepoInput, SessionInput, Shown, Step,
};
use noesis_memory::proposal::{
    check, check_judgment, check_revision, instructions, parse_output, CheckContext, Revision,
    OUTPUT_SCHEMA,
};
use noesis_memory::reshape::{archive_if_weak, decayed, is_live, judged, verified, verify_due};
use noesis_memory::verifier::Verifier;

use crate::config::MemoryConfig;
use crate::feedback::fixer::{build_sleep_command, run_agent, SleepFiles};
use crate::log;
use crate::memory::{holds, resolve_repo, Repo};
use crate::redact::redact;
use crate::sources::transcripts::{self, read_tail};
use crate::sources::worktree;
use crate::store::episodes::{EpisodeRow, EpisodeStore};
use crate::store::feedback::FeedbackStore;
use crate::store::memory::{MemoryStore, RunOutcome, ShownRow, SleepWrite};
use crate::util::{now_secs, private_dir, write_private};

/// Digest size per repo, in characters.
const DIGEST_CHARS: usize = 40_000;
/// Repos consolidated per run, those with the most moments first.
const MAX_REPOS: usize = 3;
/// The first run looks back this far.
const FIRST_WINDOW_DAYS: i64 = 7;
/// Transcripts are read from their end, at most this much.
const TRANSCRIPT_MAX_BYTES: u64 = 32 * 1024 * 1024;
/// A sleep memory starts weaker than any the human wrote (memory.md,
/// Decided); a rewritten one starts again from here.
const PROBATION_WEIGHT: f64 = 0.3;
const INBOX_TOPIC: &str = "noesis-sleep";
/// How often the scheduler checks whether a run is due.
const SCHEDULER_TICK: Duration = Duration::from_secs(300);

pub struct SleepService {
    memory: Arc<MemoryStore>,
    episodes: Arc<EpisodeStore>,
    feedback: Arc<FeedbackStore>,
    cfg: MemoryConfig,
    /// `~/.noesis`; runs live under `sleep/`.
    home: PathBuf,
    /// The noesis repo, named as the inbox report's source project.
    source_project: PathBuf,
    /// The user's home, where host profiles keep transcripts.
    user_home: PathBuf,
    /// The inbox command (`agent-inbox`); tests swap it.
    inbox: Vec<String>,
    running: Mutex<()>,
}

/// One repo's input, before the model step.
struct RepoWork {
    repo: Repo,
    digest: String,
    refs: Vec<String>,
    sessions: u32,
    /// The repo's memories as this run has reshaped them, rejected ones
    /// included.
    existing: Vec<Memory>,
    /// Shown surfacings in the digest: reference to memory id.
    shown: HashMap<String, String>,
}

/// What one repo's answer contributes, once checked.
struct RepoPlan {
    result: SleepRepoResult,
    /// Surfacing seq, memory id, judgment, reference.
    judgments: Vec<(i64, String, String, String)>,
    revisions: Vec<Revision>,
}

/// Every memory of the repos worked in since the last sleep, as this run
/// changes it, with the reasons for each change.
#[derive(Default)]
struct Ledger {
    before: HashMap<String, Memory>,
    now: BTreeMap<String, Memory>,
    reasons: HashMap<String, Vec<String>>,
}

impl Ledger {
    fn add(&mut self, m: Memory) {
        self.before.insert(m.id.clone(), m.clone());
        self.now.insert(m.id.clone(), m);
    }

    fn get(&self, id: &str) -> Option<&Memory> {
        self.now.get(id)
    }

    fn ids(&self) -> Vec<String> {
        self.now.keys().cloned().collect()
    }

    fn of_repo(&self, repo_id: &str) -> Vec<Memory> {
        self.now
            .values()
            .filter(|m| m.repo_id == repo_id)
            .cloned()
            .collect()
    }

    /// Applies `f` to the memory; the reason it returns is recorded.
    fn change(&mut self, id: &str, f: impl FnOnce(&mut Memory) -> Option<String>) {
        if let Some(m) = self.now.get_mut(id) {
            if let Some(reason) = f(m) {
                self.reasons.entry(id.to_string()).or_default().push(reason);
            }
        }
    }

    /// The memories to rewrite in the store, and the weight or state
    /// changes for the diff.
    fn finish(self) -> (Vec<Memory>, Vec<MemoryChange>) {
        let mut updates = Vec::new();
        let mut changes = Vec::new();
        for (id, m) in self.now {
            let b = &self.before[&id];
            if *b == m {
                continue;
            }
            if b.weight != m.weight || b.state != m.state {
                changes.push(MemoryChange {
                    memory_id: id.clone(),
                    repo_id: m.repo_id.clone(),
                    place: m.place.clone(),
                    text: m.text.clone(),
                    from_state: b.state.clone(),
                    to_state: m.state.clone(),
                    from_weight: b.weight,
                    to_weight: m.weight,
                    reasons: self.reasons.get(&id).cloned().unwrap_or_default(),
                });
            }
            updates.push(m);
        }
        changes.sort_by(|a, b| {
            a.repo_id
                .cmp(&b.repo_id)
                .then(a.memory_id.cmp(&b.memory_id))
        });
        (updates, changes)
    }
}

impl SleepService {
    pub fn new(
        memory: Arc<MemoryStore>,
        episodes: Arc<EpisodeStore>,
        feedback: Arc<FeedbackStore>,
        cfg: MemoryConfig,
        home: PathBuf,
        source_project: PathBuf,
        user_home: PathBuf,
    ) -> Self {
        Self {
            memory,
            episodes,
            feedback,
            cfg,
            home,
            source_project,
            user_home,
            inbox: vec!["agent-inbox".into()],
            running: Mutex::new(()),
        }
    }

    /// Delivers through `argv` instead of `agent-inbox`.
    pub fn with_inbox(mut self, argv: Vec<String>) -> Self {
        self.inbox = argv;
        self
    }

    /// `noesis eval memory`: the withheld comparison and the supporting
    /// metrics over surfacings since `since`. Here because sleep already
    /// holds every store and the transcripts' home.
    pub fn report(&self, r: &MemoryReportRequest) -> Result<MemoryReport> {
        crate::memory_report::report(
            &self.memory,
            &self.episodes,
            &self.user_home,
            &self.cfg,
            r.since,
        )
    }

    /// One run, now. Returns the report; an error means the run could not
    /// start, gather its input or write its result, and is recorded as a
    /// failed run.
    pub fn run(&self, req: &SleepRequest) -> Result<SleepReport> {
        let _guard = self
            .running
            .try_lock()
            .map_err(|_| anyhow!("a sleep run is already in progress"))?;
        let now = now_secs();
        let since = match req.days {
            Some(d) => now - i64::from(d) * 86_400,
            None => self
                .memory
                .last_completed_start()?
                .unwrap_or(now - FIRST_WINDOW_DAYS * 86_400),
        };
        let hex = uuid::Uuid::new_v4().simple().to_string();
        let run_id = format!("sleep-{}", &hex[..6]);
        if !req.dry_run {
            self.memory.start_run(&run_id, since)?;
        }
        log!("sleep {run_id} started (since {} UTC)", format_utc(since));

        let mut report = match self.consolidate(&run_id, since, now, req.dry_run) {
            Ok(r) => r,
            Err(e) => {
                if !req.dry_run {
                    self.memory.finish_run(
                        &run_id,
                        &RunOutcome {
                            status: "failed".into(),
                            added: 0,
                            dropped: 0,
                            error: Some(format!("{e:#}")),
                            diff_path: None,
                        },
                    )?;
                }
                log!("sleep {run_id} failed: {e:#}");
                return Err(e);
            }
        };

        let diff_path = self.write_diff(&report, now)?;
        report.diff_path = Some(diff_path.display().to_string());
        if !req.dry_run {
            if let Err(e) = self.deliver(&report, &diff_path) {
                log!("sleep {run_id}: inbox delivery failed: {e:#}");
                report.error = Some(format!("inbox delivery failed: {e:#}"));
            }
            self.memory.finish_run(
                &run_id,
                &RunOutcome {
                    status: report.status.clone(),
                    added: report.repos.iter().map(|r| r.added.len()).sum(),
                    dropped: report.repos.iter().map(|r| r.dropped.len()).sum(),
                    error: report.error.clone(),
                    diff_path: report.diff_path.clone(),
                },
            )?;
        }
        log!(
            "sleep {run_id} {}: {} ({})",
            report.status,
            diff::summary(&report),
            diff_path.display()
        );
        Ok(report)
    }

    /// Runs when due: sleep is on, no tool call for `sleep_idle_minutes`,
    /// and no run started in the last `sleep_every_hours`.
    pub fn run_if_due(&self) -> Result<Option<SleepReport>> {
        if !self.cfg.sleep {
            return Ok(None);
        }
        let now = now_secs();
        let idle = self.episodes.last_ended_at()?.map_or(true, |t| {
            now - t >= i64::from(self.cfg.sleep_idle_minutes) * 60
        });
        let due = self.memory.last_run_started()?.map_or(true, |t| {
            now - t >= i64::from(self.cfg.sleep_every_hours) * 3600
        });
        if !(idle && due) {
            return Ok(None);
        }
        self.run(&SleepRequest {
            days: None,
            dry_run: false,
        })
        .map(Some)
    }

    fn consolidate(
        &self,
        run_id: &str,
        since: i64,
        now: i64,
        dry_run: bool,
    ) -> Result<SleepReport> {
        let inputs = self.gather(since)?;

        // Reshape only where there was work: a memory whose repo was not
        // touched had no chance to be used, so it neither decays nor is
        // verified.
        let mut ledger = Ledger::default();
        for (repo, _) in &inputs {
            for m in self.memory.list(Some(&repo.id), true)? {
                ledger.add(m);
            }
        }
        let roots: HashMap<String, PathBuf> = inputs
            .iter()
            .map(|(r, _)| (r.id.clone(), r.root.clone()))
            .collect();
        self.verify_and_decay(&mut ledger, &roots, now);

        let mut work = Vec::new();
        for (repo, mut input) in inputs {
            let (rejected, existing): (Vec<Memory>, Vec<Memory>) = ledger
                .of_repo(&repo.id)
                .into_iter()
                .partition(|m| m.state == "rejected");
            input.existing = existing;
            input.rejected = rejected;
            let digest = render_digest(&input, DIGEST_CHARS);
            if digest.refs.is_empty() {
                continue;
            }
            let mut all = input.existing;
            all.extend(input.rejected);
            work.push(RepoWork {
                sessions: digest.sessions as u32,
                repo,
                digest: digest.text,
                refs: digest.refs,
                existing: all,
                shown: digest.shown.into_iter().collect(),
            });
        }
        work.sort_by(|a, b| {
            b.refs
                .len()
                .cmp(&a.refs.len())
                .then(a.repo.id.cmp(&b.repo.id))
        });
        if work.len() > MAX_REPOS {
            log!(
                "sleep {run_id}: {} repos have moments; consolidating the {MAX_REPOS} with the most",
                work.len()
            );
            work.truncate(MAX_REPOS);
        }

        let run_dir = self.home.join("sleep").join(run_id);
        let mut repos = Vec::new();
        let mut write = SleepWrite::default();
        for w in &work {
            match self.consolidate_repo(&run_dir, w) {
                Ok(plan) => {
                    for (seq, memory_id, judgment, reference) in &plan.judgments {
                        ledger.change(memory_id, |m| {
                            judged(m, judgment).map(|r| format!("{r} ({reference})"))
                        });
                        write.judgments.push((*seq, judgment.clone()));
                    }
                    for r in &plan.revisions {
                        apply_revision(&mut ledger, r);
                    }
                    write.inserts.extend(plan.result.added.iter().cloned());
                    repos.push(plan.result);
                }
                Err(e) => {
                    log!("sleep {run_id}: {} failed: {e:#}", w.repo.id);
                    repos.push(SleepRepoResult {
                        repo_id: w.repo.id.clone(),
                        sessions: w.sessions,
                        moments: w.refs.len() as u32,
                        added: vec![],
                        dropped: vec![],
                        judged: vec![],
                        revised: vec![],
                        error: Some(format!("{e:#}")),
                    });
                }
            }
        }
        for id in ledger.ids() {
            ledger.change(&id, archive_if_weak);
        }
        let (updates, changes) = ledger.finish();
        write.updates = updates;
        if !dry_run {
            self.memory
                .write_sleep(&write)
                .context("write the run's memory changes")?;
        }

        let status = if dry_run {
            "dry-run"
        } else if repos.is_empty() {
            "nothing"
        } else if repos.iter().any(|r| r.error.is_some()) {
            "failed"
        } else {
            "ok"
        };
        Ok(SleepReport {
            run_id: run_id.to_string(),
            status: status.into(),
            since,
            repos,
            diff_path: None,
            error: None,
            changes,
        })
    }

    /// Spaced verification (4.4), then downscaling (3.3), for every live
    /// memory in the ledger. A verifier that cannot run changes nothing
    /// and is logged.
    fn verify_and_decay(&self, ledger: &mut Ledger, roots: &HashMap<String, PathBuf>, now: i64) {
        for id in ledger.ids() {
            let Some(m) = ledger.get(&id).cloned() else {
                continue;
            };
            if !is_live(&m.state) {
                continue;
            }
            if self.cfg.spaced_verification && verify_due(&m, now) {
                let spec = m.verifier.as_deref().unwrap_or_default();
                let result = Verifier::parse(spec).map_err(|e| anyhow!(e)).and_then(|v| {
                    let root = roots
                        .get(&m.repo_id)
                        .ok_or_else(|| anyhow!("no checkout of {} in this run", m.repo_id))?;
                    holds(&v, root)
                });
                match result {
                    Ok(passed) => ledger.change(&id, |m| Some(verified(m, passed, now).into())),
                    Err(e) => log!("sleep: verifier of {id} could not run: {e:#}"),
                }
            }
            if self.cfg.decay < 1.0 {
                ledger.change(&id, |m| Some(decayed(m, self.cfg.decay)));
            }
        }
    }

    /// Everything since `since`, per repo, with no memories filled in yet.
    fn gather(&self, since: i64) -> Result<Vec<(Repo, RepoInput)>> {
        let mut by_session: BTreeMap<String, Vec<EpisodeRow>> = BTreeMap::new();
        for row in self.episodes.since(since)? {
            by_session
                .entry(row.session_id.clone())
                .or_default()
                .push(row);
        }
        let mut blocks: HashMap<String, Vec<Block>> = HashMap::new();
        for s in self.episodes.stops_since(since)? {
            let StopRecord {
                session_id,
                decision,
                after_seq,
                at,
                ..
            } = s;
            if decision == "block" {
                blocks
                    .entry(session_id)
                    .or_default()
                    .push(Block { at, after_seq });
            }
        }
        let mut shown_rows: HashMap<String, Vec<ShownRow>> = HashMap::new();
        for row in self.memory.shown_unjudged_since(since)? {
            shown_rows
                .entry(row.session_id.clone())
                .or_default()
                .push(row);
        }
        let mut memories: HashMap<String, Option<Memory>> = HashMap::new();

        let mut repos: HashMap<String, Option<Repo>> = HashMap::new();
        let mut repo_of = |cwd: &str| -> Result<Option<Repo>> {
            if let Some(r) = repos.get(cwd) {
                return Ok(r.clone());
            }
            let r = resolve_repo(Path::new(cwd))?;
            repos.insert(cwd.to_string(), r.clone());
            Ok(r)
        };

        let mut inputs: BTreeMap<String, (Repo, RepoInput)> = BTreeMap::new();

        for (session_id, rows) in by_session {
            // Each episode belongs to the repo it ran in; an edit made from
            // outside one, to the repo of the file it edited. A session can
            // feed several repos.
            let mut by_repo: BTreeMap<String, (Repo, Vec<EpisodeRow>)> = BTreeMap::new();
            for row in rows.iter() {
                let mut repo = match row.cwd.as_deref() {
                    Some(cwd) => repo_of(cwd)?,
                    None => None,
                };
                if repo.is_none() && row.kind == "edit" && row.summary.starts_with('/') {
                    if let Some(dir) = Path::new(&row.summary).parent() {
                        repo = repo_of(&dir.display().to_string())?;
                    }
                }
                if let Some(repo) = repo {
                    by_repo
                        .entry(repo.id.clone())
                        .or_insert_with(|| (repo, Vec::new()))
                        .1
                        .push(row.clone());
                }
            }
            if by_repo.is_empty() {
                continue;
            }
            let host = rows
                .iter()
                .find_map(|r| r.host.clone())
                .unwrap_or_else(|| "claude".into());
            let transcript = match rows.iter().find_map(|r| r.transcript_path.clone()) {
                Some(p) => Some(PathBuf::from(p)),
                // Episodes from before they carried their transcript path.
                None => transcripts::find(&self.user_home, &session_id)?,
            };
            let session_prompts: Vec<_> = match &transcript {
                Some(path) => match read_tail(path, TRANSCRIPT_MAX_BYTES) {
                    Ok(text) => prompts(&text)
                        .into_iter()
                        .filter(|p| p.at >= since)
                        .collect(),
                    Err(e) => {
                        log!(
                            "sleep: transcript {} unreadable, prompts left out: {e:#}",
                            path.display()
                        );
                        vec![]
                    }
                },
                None => vec![],
            };
            let session_blocks = blocks.remove(&session_id).unwrap_or_default();
            let session_shown = shown_rows.remove(&session_id).unwrap_or_default();
            for (_, (repo, rows)) in by_repo {
                // Memories shown in this session that belong to this repo
                // and can still change.
                let mut shown = Vec::new();
                for row in &session_shown {
                    if !memories.contains_key(&row.memory_id) {
                        let m = self.memory.get(&row.memory_id)?;
                        memories.insert(row.memory_id.clone(), m);
                    }
                    let Some(m) = memories[&row.memory_id].as_ref() else {
                        continue;
                    };
                    if m.repo_id == repo.id && is_live(&m.state) {
                        shown.push(Shown {
                            seq: row.seq,
                            memory_id: m.id.clone(),
                            text: m.text.clone(),
                            tool_use_id: row.tool_use_id.clone(),
                            at: row.at,
                        });
                    }
                }
                let steps = rows
                    .into_iter()
                    .map(|r| Step {
                        id: r.id,
                        at: r.ended_at,
                        seq: r.seq,
                        tool: r.tool,
                        summary: r.summary,
                        kind: r.kind,
                        verify_class: r.verify_class,
                        outcome: r.outcome,
                        output_tail: r.output_tail,
                        prediction: r.prediction,
                        verdict: r.verdict,
                        verdict_detail: r.verdict_detail,
                    })
                    .collect();
                entry(&mut inputs, &repo).sessions.push(SessionInput {
                    blocks: session_blocks.clone(),
                    session_id: session_id.clone(),
                    host: host.clone(),
                    steps,
                    prompts: session_prompts.clone(),
                    shown,
                });
            }
        }

        for n in self.feedback.list(true)? {
            if n.created_at < since {
                continue;
            }
            let Some(cwd) = n.cwd.as_deref() else {
                continue;
            };
            if let Some(repo) = repo_of(cwd)? {
                entry(&mut inputs, &repo).notes.push(Note {
                    id: n.id,
                    at: n.created_at,
                    comment: n.comment,
                });
            }
        }
        Ok(inputs.into_values().collect())
    }

    fn consolidate_repo(&self, run_dir: &Path, w: &RepoWork) -> Result<RepoPlan> {
        let dir = run_dir.join(slug(&w.repo.id));
        fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        private_dir(&dir).with_context(|| format!("restrict {}", dir.display()))?;
        let path = |name: &str| dir.join(name);
        let (digest, schema, instr, result, log_path) = (
            path("digest.md"),
            path("schema.json"),
            path("instructions.md"),
            path("answer.json"),
            path("agent.log"),
        );
        // Transcript excerpts go to a model: redact them first (D8).
        write_private(&digest, &redact(&w.digest).0)?;
        write_private(&schema, OUTPUT_SCHEMA)?;
        let max = self.cfg.max_new_per_repo as usize;
        let prompt = instructions(&digest.display().to_string(), max, self.cfg.judge);
        write_private(&instr, &prompt)?;

        let files = SleepFiles {
            instructions: &instr,
            digest: &digest,
            schema: &schema,
            result: &result,
        };
        let (cmd, answer_on_stdout) =
            build_sleep_command(&self.cfg.sleeper, &w.repo.root, &prompt, &files)?;
        let log_file =
            File::create(&log_path).with_context(|| format!("create {}", log_path.display()))?;
        let stdout = if answer_on_stdout {
            File::create(&result).with_context(|| format!("create {}", result.display()))?
        } else {
            log_file.try_clone()?
        };
        let run = run_agent(
            cmd,
            stdout,
            log_file,
            &log_path,
            Duration::from_secs(self.cfg.sleep_timeout_secs),
        )?;
        if run.timed_out {
            bail!(
                "the sleeper timed out after {}s (log: {})",
                self.cfg.sleep_timeout_secs,
                log_path.display()
            );
        }
        if !run.success {
            bail!(
                "the sleeper exited {} (log: {})",
                run.exit,
                log_path.display()
            );
        }
        let text = fs::read_to_string(&result)
            .with_context(|| format!("read the sleeper's answer {}", result.display()))?;
        let answer = parse_output(&text)
            .map_err(|e| anyhow!("invalid answer ({e}); see {}", result.display()))?;

        let repo_files = worktree::files(&w.repo.root)?;
        let refs: HashSet<String> = w.refs.iter().cloned().collect();
        let ctx = CheckContext {
            refs: &refs,
            files: &repo_files,
            existing: &w.existing,
        };
        // A claim written to the store must hold now and carry no secret.
        let io_checks = |text: &str, verifier: Option<&str>| -> Result<(), String> {
            if redact(text).1 > 0 {
                return Err("the text looks like it contains a secret".into());
            }
            if let Some(spec) = verifier {
                let v = Verifier::parse(spec)?;
                match holds(&v, &w.repo.root) {
                    Ok(true) => {}
                    Ok(false) => return Err("its verifier does not hold now".into()),
                    Err(e) => return Err(format!("its verifier could not run: {e:#}")),
                }
            }
            Ok(())
        };

        let mut accepted = Vec::new();
        let mut dropped = Vec::new();
        for p in &answer.memories {
            let verdict = check(p, &ctx, &accepted).and_then(|p| {
                io_checks(&p.text, p.verifier.as_deref())?;
                if accepted.len() >= max {
                    return Err(format!("over the limit of {max} new memories per run"));
                }
                Ok(p)
            });
            match verdict {
                Ok(p) => accepted.push(p),
                Err(reason) => dropped.push(DroppedProposal {
                    place: p.place.clone(),
                    text: p.text.clone(),
                    reason,
                }),
            }
        }

        let mut judgments = Vec::new();
        let mut judged_refs = HashSet::new();
        let mut judged_out = Vec::new();
        for j in &answer.judgments {
            let verdict = if self.cfg.judge {
                check_judgment(j, &w.shown, &judged_refs).and_then(|memory_id| {
                    let seq = j
                        .surfacing
                        .strip_prefix("s:")
                        .and_then(|n| n.parse::<i64>().ok())
                        .ok_or(format!("{} is not an `s:<n>` reference", j.surfacing))?;
                    Ok((seq, memory_id))
                })
            } else {
                Err("judging is off".into())
            };
            match verdict {
                Ok((seq, memory_id)) => {
                    judged_refs.insert(j.surfacing.clone());
                    judged_out.push(JudgedSurfacing {
                        reference: j.surfacing.clone(),
                        memory_id: memory_id.clone(),
                        judgment: j.judgment.clone(),
                        why: j.why.clone(),
                    });
                    judgments.push((seq, memory_id, j.judgment.clone(), j.surfacing.clone()));
                }
                Err(reason) => dropped.push(DroppedProposal {
                    place: j.surfacing.clone(),
                    text: format!("judged {}: {}", j.judgment, j.why),
                    reason,
                }),
            }
        }

        let mut revisions = Vec::new();
        let mut revised_ids = HashSet::new();
        for r in &answer.revisions {
            let verdict = if self.cfg.judge {
                check_revision(r, &ctx, &accepted, &revised_ids).and_then(|()| match &r.text {
                    Some(t) => io_checks(t, r.verifier.as_deref()),
                    None => Ok(()),
                })
            } else {
                Err("revising is off".into())
            };
            match verdict {
                Ok(()) => {
                    revised_ids.insert(r.memory.clone());
                    if let Some(into) = &r.into {
                        revised_ids.insert(into.clone());
                    }
                    revisions.push(r.clone());
                }
                Err(reason) => dropped.push(DroppedProposal {
                    place: r.memory.clone(),
                    text: format!("{} {}: {}", r.action, r.memory, r.why),
                    reason,
                }),
            }
        }

        let added: Vec<Memory> = accepted
            .into_iter()
            .map(|p| Memory {
                id: MemoryStore::generate_id(),
                repo_id: w.repo.id.clone(),
                place: p.place,
                cue: p.cue,
                text: p.text,
                verifier: p.verifier,
                weight: PROBATION_WEIGHT,
                state: "probation".into(),
                source: "sleep".into(),
                created_at: now_secs(),
                evidence: p.evidence,
                ..Memory::default()
            })
            .collect();
        Ok(RepoPlan {
            result: SleepRepoResult {
                repo_id: w.repo.id.clone(),
                sessions: w.sessions,
                moments: w.refs.len() as u32,
                added,
                dropped,
                judged: judged_out,
                revised: revisions
                    .iter()
                    .map(|r| MemoryRevision {
                        action: r.action.clone(),
                        memory_id: r.memory.clone(),
                        into: r.into.clone(),
                        text: r.text.clone(),
                        verifier: r.verifier.clone(),
                        why: r.why.clone(),
                    })
                    .collect(),
                error: None,
            },
            judgments,
            revisions,
        })
    }

    fn write_diff(&self, r: &SleepReport, started: i64) -> Result<PathBuf> {
        let dir = self.home.join("sleep");
        private_dir(&dir).with_context(|| format!("create {}", dir.display()))?;
        let date = format_utc(started).replace([' ', ':'], "-");
        let path = dir.join(format!("{date}-{}.md", r.run_id));
        write_private(
            &path,
            &diff::render(r, &format_utc(started), &format_utc(r.since)),
        )?;
        Ok(path)
    }

    /// Hands the diff to agent-inbox. A failure is returned, never dropped.
    fn deliver(&self, r: &SleepReport, diff_path: &Path) -> Result<()> {
        let (prog, prefix) = self
            .inbox
            .split_first()
            .ok_or_else(|| anyhow!("no inbox command"))?;
        let out = Command::new(prog)
            .args(prefix)
            .args(["emit", "--topic", INBOX_TOPIC])
            .args(["--title", "Noesis sleep: memory changes"])
            .args(["--cadence", "daily"])
            .arg("--summary")
            .arg(diff::summary(r))
            .arg("--run-id")
            .arg(&r.run_id)
            .arg("--source-project")
            .arg(&self.source_project)
            .arg("--artifact")
            .arg(format!("{}:terminal", diff_path.display()))
            .output()
            .context("run agent-inbox emit")?;
        if !out.status.success() {
            bail!(
                "agent-inbox emit exited {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }
}

/// Applies a checked revision to the ledger. A rewritten memory, or a merge
/// target given new text, is unreviewed again: `probation`, at least the
/// probation weight, verified afresh next sleep.
fn apply_revision(ledger: &mut Ledger, r: &Revision) {
    let rewrite = |m: &mut Memory, text: &str, verifier: Option<String>| {
        m.text = text.to_string();
        m.verifier = verifier;
        m.state = "probation".into();
        m.weight = m.weight.max(PROBATION_WEIGHT);
        m.verify_interval_days = None;
        m.next_verify_at = None;
    };
    let cite = |m: &mut Memory, more: &[String]| {
        for e in more {
            if !m.evidence.contains(e) {
                m.evidence.push(e.clone());
            }
        }
    };
    match (r.action.as_str(), r.into.as_deref()) {
        ("rewrite", _) => ledger.change(&r.memory, |m| {
            rewrite(m, r.text.as_deref().unwrap_or_default(), r.verifier.clone());
            cite(m, &r.evidence);
            Some("rewritten by sleep".into())
        }),
        ("merge", Some(into)) => {
            let carried = ledger
                .get(&r.memory)
                .map(|m| m.evidence.clone())
                .unwrap_or_default();
            ledger.change(&r.memory, |m| {
                m.state = "archived".into();
                m.merged_into = Some(into.to_string());
                Some(format!("merged into {into}"))
            });
            ledger.change(into, |m| {
                if let Some(t) = &r.text {
                    rewrite(m, t, r.verifier.clone());
                }
                cite(m, &carried);
                cite(m, &r.evidence);
                Some(format!("{} merged into it", r.memory))
            });
        }
        _ => ledger.change(&r.memory, |m| {
            m.state = "archived".into();
            Some("archived by sleep".into())
        }),
    }
}

/// Checks every few minutes whether a run is due. Errors are logged; the
/// next tick tries again.
pub fn spawn_scheduler(svc: Arc<SleepService>) -> thread::JoinHandle<()> {
    thread::spawn(move || loop {
        thread::sleep(SCHEDULER_TICK);
        if let Err(e) = svc.run_if_due() {
            log!("scheduled sleep failed: {e:#}");
        }
    })
}

fn entry<'a>(
    inputs: &'a mut BTreeMap<String, (Repo, RepoInput)>,
    repo: &Repo,
) -> &'a mut RepoInput {
    &mut inputs
        .entry(repo.id.clone())
        .or_insert_with(|| {
            (
                repo.clone(),
                RepoInput {
                    repo_id: repo.id.clone(),
                    root: repo.root.display().to_string(),
                    sessions: vec![],
                    notes: vec![],
                    existing: vec![],
                    rejected: vec![],
                },
            )
        })
        .1
}

pub(crate) fn slug(repo_id: &str) -> String {
    repo_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::FixerConfig;
    use crate::store::episodes::NewEpisode;
    use noesis_contracts::{FeedbackAnchor, FeedbackSource, NewFeedback};
    use std::os::unix::fs::PermissionsExt;

    struct Fixture {
        dir: tempfile::TempDir,
        repo: PathBuf,
        episodes: Arc<EpisodeStore>,
        memory: Arc<MemoryStore>,
        feedback: Arc<FeedbackStore>,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(repo.join("src/db.rs"), "pub fn migrate() {}\n").unwrap();
        let ok = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let repo = fs::canonicalize(&repo).unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let db = home.join("state.db");
        Fixture {
            episodes: Arc::new(EpisodeStore::open(&db).unwrap()),
            memory: Arc::new(MemoryStore::open(&db).unwrap()),
            feedback: Arc::new(FeedbackStore::open(&home).unwrap()),
            repo,
            dir,
        }
    }

    impl Fixture {
        fn home(&self) -> PathBuf {
            self.dir.path().join("home")
        }

        /// A session where `cargo test` failed, src/db.rs was edited, and
        /// it passed.
        fn fail_then_fix(&self, session: &str) {
            let ep = |id: &str, kind: &str, class: Option<&str>, outcome: &str, summary: String| {
                NewEpisode {
                    id: id.into(),
                    session_id: session.into(),
                    prompt_id: Some("p".into()),
                    cwd: Some(self.repo.display().to_string()),
                    tool: "Bash".into(),
                    summary,
                    kind: kind.into(),
                    verify_class: class.map(str::to_string),
                    outcome: outcome.into(),
                    exit_code: None,
                    output_tail: "error[E0425]: cannot find function `migrate`".into(),
                    duration_ms: None,
                    prediction: None,
                    verdict: None,
                    verdict_detail: None,
                    tree_fp: None,
                    tree_root: None,
                    tree_base: None,
                    transcript_path: None,
                    host: None,
                }
            };
            let db = self.repo.join("src/db.rs").display().to_string();
            for e in [
                ep(
                    "t1",
                    "verify",
                    Some("cargo test"),
                    "fail",
                    "cargo test".into(),
                ),
                ep("t2", "edit", None, "ok", db),
                ep(
                    "t3",
                    "verify",
                    Some("cargo test"),
                    "ok",
                    "cargo test".into(),
                ),
            ] {
                self.episodes.insert(&e).unwrap();
            }
        }

        /// A sleeper that checks it runs with noesis hooks off, saves the
        /// digest it was given, and answers `answer`.
        fn sleeper(&self, answer: &str) -> FixerConfig {
            let script = self.dir.path().join("sleeper.sh");
            let answer_file = self.dir.path().join("answer.json");
            fs::write(&answer_file, answer).unwrap();
            fs::write(
                &script,
                format!(
                    "#!/bin/sh\n[ \"$NOESIS_HOOKS\" = off ] || exit 3\ncp \"$NOESIS_SLEEP_DIGEST\" {seen}\ncp {answer} \"$NOESIS_SLEEP_RESULT\"\n",
                    seen = self.dir.path().join("seen.md").display(),
                    answer = answer_file.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
            FixerConfig::Command {
                argv: vec![script.display().to_string()],
            }
        }

        fn service(&self, sleeper: FixerConfig) -> SleepService {
            let inbox_log = self.dir.path().join("inbox.log");
            SleepService::new(
                self.memory.clone(),
                self.episodes.clone(),
                self.feedback.clone(),
                MemoryConfig {
                    sleeper,
                    max_new_per_repo: 2,
                    ..MemoryConfig::default()
                },
                self.home(),
                self.repo.clone(),
                self.dir.path().join("user"),
            )
            .with_inbox(vec![
                "sh".into(),
                "-c".into(),
                format!("echo \"$@\" >> {}", inbox_log.display()),
                "inbox".into(),
            ])
        }

        fn inbox(&self) -> String {
            fs::read_to_string(self.dir.path().join("inbox.log")).unwrap_or_default()
        }
    }

    fn answer(items: &[(&str, &str, Option<&str>, &[&str])]) -> String {
        let memories: Vec<serde_json::Value> = items
            .iter()
            .map(|(place, text, verifier, evidence)| {
                serde_json::json!({"place": place, "cue": null, "text": text,
                    "verifier": verifier, "evidence": evidence, "why": "w"})
            })
            .collect();
        serde_json::json!({ "memories": memories }).to_string()
    }

    fn run(svc: &SleepService, dry_run: bool) -> SleepReport {
        svc.run(&SleepRequest {
            days: Some(1),
            dry_run,
        })
        .unwrap()
    }

    #[test]
    fn a_run_writes_checked_memories_as_unreviewed_and_reports_the_rest() {
        let f = fixture();
        f.fail_then_fix("session-1");
        f.feedback
            .insert(
                "fb-1",
                &NewFeedback {
                    comment: "it keeps forgetting migrate()".into(),
                    anchor: FeedbackAnchor::Unanchored,
                    cwd: Some(f.repo.display().to_string()),
                    source: FeedbackSource::Cli,
                },
                0,
            )
            .unwrap();
        let svc = f.service(f.sleeper(&answer(&[
            (
                "path:src/db.rs",
                "New tables need a migrate() step.",
                Some("contains:src/db.rs:fn migrate"),
                &["e:t1", "fb-1"],
            ),
            ("path:src/db.rs", "Made up.", None, &["e:nope"]),
            ("path:src/gone.rs", "Wrong place.", None, &["e:t1"]),
            (
                "path:src/db.rs",
                "Stale claim.",
                Some("contains:src/db.rs:fn open"),
                &["e:t1"],
            ),
            (
                "path:src/db.rs",
                "New tables need a migrate() step!",
                None,
                &["e:t1"],
            ),
        ])));
        let r = run(&svc, false);
        assert_eq!(r.status, "ok", "{r:?}");
        let repo = &r.repos[0];
        assert_eq!(repo.added.len(), 1, "{repo:?}");
        let reasons: Vec<&str> = repo.dropped.iter().map(|d| d.reason.as_str()).collect();
        assert!(reasons[0].contains("not in the digest"), "{reasons:?}");
        assert!(reasons[1].contains("matches no file"));
        assert!(reasons[2].contains("does not hold now"));
        assert!(reasons[3].contains("another proposal"));

        let stored = f.memory.list(None, true).unwrap();
        assert_eq!(stored.len(), 1);
        let m = &stored[0];
        assert_eq!(
            (m.state.as_str(), m.source.as_str(), m.weight),
            ("probation", "sleep", PROBATION_WEIGHT)
        );
        assert_eq!(m.evidence, ["e:t1", "fb-1"]);

        let seen = fs::read_to_string(f.dir.path().join("seen.md")).unwrap();
        assert!(
            seen.contains("[e:t1] FAILED THEN FIXED: `cargo test`"),
            "{seen}"
        );
        assert!(seen.contains("src/db.rs"));
        assert!(seen.contains("[fb-1]"));

        let diff = fs::read_to_string(r.diff_path.as_deref().unwrap()).unwrap();
        assert!(
            diff.contains(&format!("`{}` at `path:src/db.rs`", m.id)),
            "{diff}"
        );
        let inbox = f.inbox();
        assert!(
            inbox.contains("emit --topic noesis-sleep") && inbox.contains(":terminal"),
            "{inbox}"
        );
        assert!(f.memory.last_completed_start().unwrap().is_some());

        // The same evidence again: the memory exists now.
        let r = run(&svc, false);
        assert!(r.repos[0].added.is_empty());
        let dropped = &r.repos[0].dropped;
        assert!(
            dropped[0].reason.contains("duplicates memory"),
            "{dropped:?}"
        );
        assert!(
            dropped[4].reason.contains("duplicates memory"),
            "{dropped:?}"
        );
    }

    fn repo_id(f: &Fixture) -> String {
        resolve_repo(&f.repo).unwrap().unwrap().id
    }

    fn stored(f: &Fixture, id: &str, repo: &str, source: &str, state: &str, weight: f64) -> Memory {
        let m = Memory {
            id: id.into(),
            repo_id: repo.into(),
            place: "path:src/db.rs".into(),
            text: format!("Claim {id} about the database module."),
            weight,
            state: state.into(),
            source: source.into(),
            ..Memory::default()
        };
        f.memory.insert(&m).unwrap();
        m
    }

    fn show(f: &Fixture, memory: &str, session: &str, tool_use_id: &str) -> i64 {
        f.memory
            .insert_surfacing(&crate::store::memory::NewSurfacing {
                memory_id: memory,
                session_id: session,
                prompt_id: Some("p"),
                tool_use_id,
                withheld: false,
                before_first_edit: Some(true),
                chars: 40,
            })
            .unwrap();
        f.memory
            .shown_unjudged_since(0)
            .unwrap()
            .into_iter()
            .find(|r| r.memory_id == memory)
            .unwrap()
            .seq
    }

    fn full_answer(judgments: serde_json::Value, revisions: serde_json::Value) -> String {
        serde_json::json!({"memories": [], "judgments": judgments, "revisions": revisions})
            .to_string()
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn sleep_judges_shown_memories_and_revises_its_own() {
        let f = fixture();
        f.fail_then_fix("s1");
        let repo = repo_id(&f);
        stored(&f, "m-used", &repo, "sleep", "probation", 0.3);
        stored(&f, "m-stale", &repo, "sleep", "stale", 0.5);
        stored(&f, "m-dup", &repo, "sleep", "active", 0.4);
        stored(&f, "m-gone", &repo, "sleep", "active", 0.4);
        stored(&f, "m-human", &repo, "human", "active", 1.0);
        let seq = show(&f, "m-used", "s1", "t2");
        let human_seq = show(&f, "m-human", "s1", "t1");

        let svc = f.service(f.sleeper(&full_answer(
            serde_json::json!([
                {"surfacing": format!("s:{seq}"), "judgment": "used", "why": "it fixed the call"},
                {"surfacing": format!("s:{human_seq}"), "judgment": "wrong", "why": "misled it"},
                {"surfacing": "s:999", "judgment": "used", "why": "made up"}
            ]),
            serde_json::json!([
                {"action": "rewrite", "memory": "m-stale", "into": null,
                 "text": "migrate() lives in src/db.rs and runs on open.",
                 "verifier": "contains:src/db.rs:fn migrate", "evidence": ["e:t1"], "why": "stale"},
                {"action": "merge", "memory": "m-dup", "into": "m-human", "text": null,
                 "verifier": null, "evidence": [], "why": "same claim"},
                {"action": "archive", "memory": "m-gone", "into": null, "text": null,
                 "verifier": null, "evidence": [], "why": "obsolete"},
                {"action": "rewrite", "memory": "m-human", "into": null, "text": "x",
                 "verifier": null, "evidence": [], "why": "w"}
            ]),
        )));
        let r = run(&svc, false);
        assert_eq!(r.status, "ok", "{r:?}");
        let seen = fs::read_to_string(f.dir.path().join("seen.md")).unwrap();
        assert!(
            seen.contains(&format!("[s:{seq}] MEMORY SHOWN: [m-used]")),
            "{seen}"
        );
        let res = &r.repos[0];
        assert_eq!(res.judged.len(), 2, "{res:?}");
        assert_eq!(res.revised.len(), 3, "{res:?}");
        let reasons: Vec<&str> = res.dropped.iter().map(|d| d.reason.as_str()).collect();
        assert!(
            reasons.iter().any(|r| r.contains("not a shown surfacing")),
            "{reasons:?}"
        );
        // m-human was the merge target, so a second change to it is refused.
        assert!(
            reasons
                .iter()
                .any(|r| r.contains("m-human is already revised")),
            "{reasons:?}"
        );

        let get = |id: &str| f.memory.get(id).unwrap().unwrap();
        // Used: decayed (no verifier: x0.7225), then +0.3, and confirmed.
        let used = get("m-used");
        assert_eq!(used.state, "active");
        assert!(close(used.weight, 0.3 * 0.7225 + 0.3), "{}", used.weight);
        // Judged wrong: stale, even though the human wrote it.
        assert_eq!(get("m-human").state, "stale");
        let rewritten = get("m-stale");
        assert_eq!(
            (rewritten.state.as_str(), rewritten.text.as_str()),
            (
                "probation",
                "migrate() lives in src/db.rs and runs on open."
            )
        );
        assert!(rewritten.evidence.contains(&"e:t1".to_string()));
        let merged = get("m-dup");
        assert_eq!(
            (merged.state.as_str(), merged.merged_into.as_deref()),
            ("archived", Some("m-human"))
        );
        assert_eq!(
            get("m-human").text,
            "Claim m-human about the database module."
        );
        assert_eq!(get("m-gone").state, "archived");
        assert!(f.memory.shown_unjudged_since(0).unwrap().is_empty());

        let diff = fs::read_to_string(r.diff_path.as_deref().unwrap()).unwrap();
        assert!(
            diff.contains(&format!("`s:{seq}` `m-used`: **used**")),
            "{diff}"
        );
        assert!(diff.contains("merged `m-dup` into `m-human`"), "{diff}");
        assert!(diff.contains("**stale**"), "{diff}");
        assert!(f.inbox().contains("2 judged, 3 revised"), "{}", f.inbox());
    }

    #[test]
    fn verification_and_decay_touch_only_repos_worked_in() {
        let f = fixture();
        f.fail_then_fix("s1");
        let repo = repo_id(&f);
        let mut holds_now = stored(&f, "m-ok", &repo, "human", "probation", 0.3);
        holds_now.verifier = Some("contains:src/db.rs:fn migrate".into());
        let mut broken = stored(&f, "m-broken", &repo, "human", "active", 1.0);
        broken.verifier = Some("contains:src/db.rs:fn open".into());
        f.memory
            .write_sleep(&SleepWrite {
                updates: vec![holds_now, broken],
                ..SleepWrite::default()
            })
            .unwrap();
        stored(&f, "m-weak", &repo, "sleep", "active", 0.12);
        stored(
            &f,
            "m-away",
            "github.com/o/untouched",
            "human",
            "active",
            1.0,
        );

        let svc = f.service(f.sleeper(&full_answer(serde_json::json!([]), serde_json::json!([]))));
        let dry = run(&svc, true);
        assert!(!dry.changes.is_empty());
        assert_eq!(
            f.memory.get("m-ok").unwrap().unwrap().state,
            "probation",
            "dry runs write nothing"
        );

        let r = run(&svc, false);
        let get = |id: &str| f.memory.get(id).unwrap().unwrap();
        let ok = get("m-ok");
        assert_eq!(ok.state, "active", "a later verifier pass confirms it");
        assert!(close(ok.weight, (0.3 + 0.05) * 0.85), "{}", ok.weight);
        assert_eq!(ok.verify_interval_days, Some(2));
        assert_eq!(get("m-broken").state, "stale");
        assert_eq!(get("m-weak").state, "archived");
        let away = get("m-away");
        assert_eq!((away.state.as_str(), away.weight), ("active", 1.0));
        assert!(r.changes.iter().all(|c| c.memory_id != "m-away"));
        let weak = r.changes.iter().find(|c| c.memory_id == "m-weak").unwrap();
        assert_eq!(weak.reasons, ["decay x0.72", "archived: weight below 0.1"]);

        // Not due again tomorrow: the interval doubled.
        let again = run(&svc, false);
        assert!(again
            .changes
            .iter()
            .filter(|c| c.memory_id == "m-ok")
            .all(|c| !c.reasons.iter().any(|x| x.starts_with("verifier"))));
    }

    #[test]
    fn with_judging_off_judgments_and_revisions_are_dropped() {
        let f = fixture();
        f.fail_then_fix("s1");
        let repo = repo_id(&f);
        stored(&f, "m-1", &repo, "sleep", "active", 0.9);
        let seq = show(&f, "m-1", "s1", "t2");
        let svc = SleepService::new(
            f.memory.clone(),
            f.episodes.clone(),
            f.feedback.clone(),
            MemoryConfig {
                sleeper: f.sleeper(&full_answer(
                    serde_json::json!([{"surfacing": format!("s:{seq}"), "judgment": "used", "why": "w"}]),
                    serde_json::json!([{"action": "archive", "memory": "m-1", "into": null,
                        "text": null, "verifier": null, "evidence": [], "why": "w"}]),
                )),
                judge: false,
                decay: 1.0,
                ..MemoryConfig::default()
            },
            f.home(),
            f.repo.clone(),
            f.dir.path().join("user"),
        )
        .with_inbox(vec!["true".into()]);
        let r = run(&svc, false);
        let reasons: Vec<&str> = r.repos[0]
            .dropped
            .iter()
            .map(|d| d.reason.as_str())
            .collect();
        assert_eq!(reasons, ["judging is off", "revising is off"]);
        let m = f.memory.get("m-1").unwrap().unwrap();
        assert_eq!(
            (m.state.as_str(), m.weight),
            ("active", 0.9),
            "decay 1.0 is off"
        );
        let prompt = fs::read_to_string(
            fs::read_dir(f.home().join("sleep"))
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .find(|p| p.is_dir())
                .unwrap()
                .read_dir()
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path()
                .join("instructions.md"),
        )
        .unwrap();
        assert!(!prompt.contains("MEMORY SHOWN entry"));
    }

    #[test]
    fn sessions_split_by_repo_and_old_episodes_find_their_transcript() {
        let f = fixture();
        // Started outside any repo, then worked in it; no transcript path
        // recorded (episodes from before the column existed).
        let outside = f.dir.path().join("elsewhere");
        fs::create_dir_all(&outside).unwrap();
        let mut first = NewEpisode {
            id: "t0".into(),
            session_id: "sess-9".into(),
            prompt_id: None,
            cwd: Some(outside.display().to_string()),
            tool: "Bash".into(),
            summary: "ls".into(),
            kind: "other".into(),
            verify_class: None,
            outcome: "ok".into(),
            exit_code: None,
            output_tail: String::new(),
            duration_ms: None,
            prediction: None,
            verdict: None,
            verdict_detail: None,
            tree_fp: None,
            tree_root: None,
            tree_base: None,
            transcript_path: None,
            host: None,
        };
        f.episodes.insert(&first).unwrap();
        // An edit from outside the repo still belongs to it.
        first.id = "t0b".into();
        first.kind = "edit".into();
        first.tool = "Edit".into();
        first.summary = f.repo.join("src/db.rs").display().to_string();
        f.episodes.insert(&first).unwrap();
        f.fail_then_fix("sess-9");

        let projects = f.dir.path().join("user/.claude/projects/-x");
        fs::create_dir_all(&projects).unwrap();
        let now = noesis_episodes::prompts::format_utc(now_secs());
        let ts = format!("{}:00Z", now.replace(' ', "T"));
        let line = |text: &str| {
            serde_json::json!({"type": "user", "timestamp": ts, "message": {"content": text}})
                .to_string()
        };
        fs::write(
            projects.join("sess-9.jsonl"),
            format!(
                "{}\n{}\n",
                line("make migrate run on open"),
                line("no, the other db file")
            ),
        )
        .unwrap();

        let r = run(&f.service(f.sleeper(&answer(&[]))), false);
        assert_eq!(r.repos.len(), 1, "{r:?}");
        assert_eq!(r.repos[0].sessions, 1);
        let seen = fs::read_to_string(f.dir.path().join("seen.md")).unwrap();
        assert!(
            seen.contains("[p:sess-9:2] USER: \"no, the other db file\""),
            "{seen}"
        );
        assert!(seen.contains("[e:t1] FAILED THEN FIXED"), "{seen}");
    }

    #[test]
    fn a_dry_run_writes_no_memory_and_delivers_nothing() {
        let f = fixture();
        f.fail_then_fix("s1");
        let svc = f.service(f.sleeper(&answer(&[("path:src/db.rs", "x y z", None, &["e:t1"])])));
        let r = run(&svc, true);
        assert_eq!(r.status, "dry-run");
        assert_eq!(r.repos[0].added.len(), 1);
        assert!(f.memory.list(None, true).unwrap().is_empty());
        assert!(f.inbox().is_empty());
        assert_eq!(
            f.memory.last_run_started().unwrap(),
            None,
            "dry runs are not runs"
        );
    }

    #[test]
    fn a_failing_or_garbled_sleeper_writes_nothing_and_does_not_move_the_window() {
        let f = fixture();
        f.fail_then_fix("s1");
        for (sleeper, expect) in [
            (
                FixerConfig::Command {
                    argv: vec!["sh".into(), "-c".into(), "exit 4".into()],
                },
                "exited",
            ),
            (
                f.sleeper("I could not find anything useful."),
                "invalid answer",
            ),
        ] {
            let r = run(&f.service(sleeper), false);
            assert_eq!(r.status, "failed");
            assert!(
                r.repos[0].error.as_deref().unwrap().contains(expect),
                "{r:?}"
            );
            assert!(f.memory.list(None, true).unwrap().is_empty());
            assert_eq!(f.memory.last_completed_start().unwrap(), None);
        }
        assert!(
            f.inbox().contains("1 failed"),
            "failures are delivered too: {}",
            f.inbox()
        );
    }

    #[test]
    fn nothing_to_read_is_a_quiet_run() {
        let f = fixture();
        let svc = f.service(FixerConfig::Command {
            argv: vec!["sh".into(), "-c".into(), "exit 9".into()],
        });
        let r = run(&svc, false);
        assert_eq!((r.status.as_str(), r.repos.len()), ("nothing", 0));
        assert!(f.inbox().contains("0 memories added"));
    }

    #[test]
    fn scheduled_runs_wait_for_idle_and_spacing_and_respect_the_flag() {
        let f = fixture();
        let quiet = |cfg: MemoryConfig| {
            SleepService::new(
                f.memory.clone(),
                f.episodes.clone(),
                f.feedback.clone(),
                cfg,
                f.home(),
                f.repo.clone(),
                f.dir.path().join("user"),
            )
            .with_inbox(vec!["true".into()])
        };
        let off = quiet(MemoryConfig {
            sleep: false,
            ..MemoryConfig::default()
        });
        assert!(off.run_if_due().unwrap().is_none());

        f.fail_then_fix("s1");
        let svc = quiet(MemoryConfig {
            sleeper: f.sleeper(&answer(&[])),
            ..MemoryConfig::default()
        });
        assert!(svc.run_if_due().unwrap().is_none(), "an episode just ended");

        let svc = quiet(MemoryConfig {
            sleeper: f.sleeper(&answer(&[])),
            sleep_idle_minutes: 0,
            ..MemoryConfig::default()
        });
        assert_eq!(svc.run_if_due().unwrap().unwrap().status, "ok");
        assert!(
            svc.run_if_due().unwrap().is_none(),
            "ran in the last 20 hours"
        );
    }
}
