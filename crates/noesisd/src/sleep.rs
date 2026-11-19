//! SleepOrchestrator (build item 2, slice 2; inspiration 3.1, 3.2, 3.5):
//! consolidates recent sessions into memories offline. It builds a digest
//! per repo from episodes, gate stops, the human's prompts and feedback
//! notes, asks a read-only headless agent for memories, checks every
//! proposal, writes each repo's accepted memories in one transaction as
//! unreviewed (`probation`), and delivers a memory diff to agent-inbox.
//! The rules live in `noesis-memory`; this module does the IO.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use noesis_contracts::{
    DroppedProposal, Memory, SleepRepoResult, SleepReport, SleepRequest, StopRecord,
};
use noesis_episodes::prompts::{format_utc, prompts};
use noesis_memory::diff;
use noesis_memory::digest::{render as render_digest, Block, Note, RepoInput, SessionInput, Step};
use noesis_memory::proposal::{check, instructions, parse_output, CheckContext, OUTPUT_SCHEMA};
use noesis_memory::verifier::Verifier;

use crate::config::MemoryConfig;
use crate::feedback::fixer::{build_sleep_command, run_agent, SleepFiles};
use crate::log;
use crate::memory::{holds, resolve_repo, Repo};
use crate::redact::redact;
use crate::sources::{transcripts, worktree};
use crate::store::episodes::{EpisodeRow, EpisodeStore};
use crate::store::feedback::FeedbackStore;
use crate::store::memory::{MemoryStore, RunOutcome};
use crate::util::{now_secs, private_dir, write_private};

/// Digest size per repo, in characters.
const DIGEST_CHARS: usize = 40_000;
/// Repos consolidated per run, those with the most moments first.
const MAX_REPOS: usize = 3;
/// The first run looks back this far.
const FIRST_WINDOW_DAYS: i64 = 7;
/// Transcripts are read from their end, at most this much.
const TRANSCRIPT_MAX_BYTES: u64 = 32 * 1024 * 1024;
/// A sleep memory starts weaker than any the human wrote (memory.md, Decided).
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
    existing: Vec<Memory>,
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

    /// One run, now. Returns the report; an error means the run could not
    /// start or gather its input, and is recorded as a failed run.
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

        let mut report = match self.consolidate(&run_id, since, req.dry_run) {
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

    fn consolidate(&self, run_id: &str, since: i64, dry_run: bool) -> Result<SleepReport> {
        let mut work = self.gather(since)?;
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
        for w in &work {
            let result = match self.consolidate_repo(&run_dir, w, dry_run) {
                Ok(r) => r,
                Err(e) => {
                    log!("sleep {run_id}: {} failed: {e:#}", w.repo.id);
                    SleepRepoResult {
                        repo_id: w.repo.id.clone(),
                        sessions: w.sessions,
                        moments: w.refs.len() as u32,
                        added: vec![],
                        dropped: vec![],
                        error: Some(format!("{e:#}")),
                    }
                }
            };
            repos.push(result);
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
        })
    }

    /// Everything since `since`, grouped by repo, as digests.
    fn gather(&self, since: i64) -> Result<Vec<RepoWork>> {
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
            for (_, (repo, rows)) in by_repo {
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

        let mut work = Vec::new();
        for (_, (repo, mut input)) in inputs {
            let (rejected, existing): (Vec<Memory>, Vec<Memory>) = self
                .memory
                .list(Some(&repo.id), true)?
                .into_iter()
                .partition(|m| m.state == "rejected");
            input.existing = existing;
            input.rejected = rejected;
            let digest = render_digest(&input, DIGEST_CHARS);
            if digest.refs.is_empty() {
                continue;
            }
            let mut all = input.existing.clone();
            all.extend(input.rejected.iter().cloned());
            work.push(RepoWork {
                sessions: digest.sessions as u32,
                repo,
                digest: digest.text,
                refs: digest.refs,
                existing: all,
            });
        }
        Ok(work)
    }

    fn consolidate_repo(
        &self,
        run_dir: &Path,
        w: &RepoWork,
        dry_run: bool,
    ) -> Result<SleepRepoResult> {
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
        let prompt = instructions(&digest.display().to_string(), max);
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
        let answer = fs::read_to_string(&result)
            .with_context(|| format!("read the sleeper's answer {}", result.display()))?;
        let proposals = parse_output(&answer)
            .map_err(|e| anyhow!("invalid answer ({e}); see {}", result.display()))?;

        let repo_files = worktree::files(&w.repo.root)?;
        let refs: HashSet<String> = w.refs.iter().cloned().collect();
        let ctx = CheckContext {
            refs: &refs,
            files: &repo_files,
            existing: &w.existing,
        };
        let mut accepted = Vec::new();
        let mut dropped = Vec::new();
        for p in &proposals {
            let verdict = check(p, &ctx, &accepted).and_then(|p| {
                if redact(&p.text).1 > 0 {
                    return Err("the text looks like it contains a secret".into());
                }
                if let Some(spec) = &p.verifier {
                    let v = Verifier::parse(spec)?;
                    match holds(&v, &w.repo.root) {
                        Ok(true) => {}
                        Ok(false) => return Err("its verifier does not hold now".into()),
                        Err(e) => return Err(format!("its verifier could not run: {e:#}")),
                    }
                }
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
                shown: 0,
                withheld: 0,
                evidence: p.evidence,
            })
            .collect();
        if !dry_run {
            self.memory.insert_all(&added)?;
        }
        Ok(SleepRepoResult {
            repo_id: w.repo.id.clone(),
            sessions: w.sessions,
            moments: w.refs.len() as u32,
            added,
            dropped,
            error: None,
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

fn slug(repo_id: &str) -> String {
    repo_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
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
