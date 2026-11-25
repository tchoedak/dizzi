//! IntentionOrchestrator (build item 6, intentions.md): captures `later:`
//! lines at `Stop`, fires due intentions at session start and on tool calls
//! that walk into their place, and closes them on `done:` / `drop:` lines
//! or from the CLI. The rules live in `noesis-intentions`.
//!
//! Not a safety path: a failure is logged and the session goes on without
//! intentions; it never fails a hook.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use noesis_contracts::{
    CloseIntention, Intention, IntentionReport, JudgeReport, JudgeRequest, JudgedIntention,
    ListIntentions, NewIntention, SessionStarted, StopRequested, ToolEnded,
};
use noesis_intentions::judge::{
    instructions as judge_instructions, parse as parse_judgments, ToJudge, JUDGE_WINDOW_SECS,
    OUTPUT_SCHEMA,
};
use noesis_intentions::report::report;
use noesis_intentions::{
    check_text, due_at_start, normalized, parse_date, parse_lines, render, utc_date, Cue, Line,
    INSTRUCTION,
};
use noesis_memory::place::{walked, Place};
use noesis_memory::surface::withheld;

use crate::config::IntentionsConfig;
use crate::feedback::fixer::{build_review_command, run_agent, ReviewFiles};
use crate::log;
use crate::memory::{resolve_repo, Repo};
use crate::memory_report::session_prompts;
use crate::redact::redact;
use crate::sleep::slug;
use crate::store::episodes::EpisodeStore;
use crate::store::intentions::{Fired, IntentionStore, Judgeable};
use crate::util::{now_secs, private_dir, write_private};

const SCHEDULER_TICK: Duration = Duration::from_secs(300);

pub struct IntentionService {
    store: Arc<IntentionStore>,
    episodes: Arc<EpisodeStore>,
    cfg: IntentionsConfig,
    /// Judge runs go under `<home>/intentions-judge/`.
    home: PathBuf,
    /// Where host transcripts are found.
    user_home: PathBuf,
    repos: Mutex<HashMap<String, Option<Repo>>>,
    judging: Mutex<()>,
}

impl IntentionService {
    pub fn new(
        store: Arc<IntentionStore>,
        episodes: Arc<EpisodeStore>,
        cfg: IntentionsConfig,
        home: PathBuf,
        user_home: PathBuf,
    ) -> Self {
        Self {
            store,
            episodes,
            cfg,
            home,
            user_home,
            repos: Mutex::new(HashMap::new()),
            judging: Mutex::new(()),
        }
    }

    fn repo(&self, cwd: &str) -> Result<Option<Repo>> {
        let mut cache = self
            .repos
            .lock()
            .map_err(|_| anyhow!("repo cache lock poisoned"))?;
        if let Some(r) = cache.get(cwd) {
            return Ok(r.clone());
        }
        let repo = resolve_repo(Path::new(cwd))?;
        cache.insert(cwd.to_string(), repo.clone());
        Ok(repo)
    }

    /// The session-start context: the instruction, then the intentions
    /// due in this repo.
    pub fn session_start(&self, s: &SessionStarted) -> Option<String> {
        if !self.cfg.enabled {
            return None;
        }
        let due = match self.fire_at_start(s) {
            Ok(block) => block,
            Err(e) => {
                log!("intentions at start of {} failed: {e:#}", s.session_id);
                None
            }
        };
        let instruction = self.cfg.capture.then(|| INSTRUCTION.to_string());
        match (instruction, due) {
            (Some(a), Some(b)) => Some(format!("{a}\n\n{b}")),
            (a, b) => a.or(b),
        }
    }

    fn fire_at_start(&self, s: &SessionStarted) -> Result<Option<String>> {
        let Some(cwd) = s.cwd.as_deref() else {
            return Ok(None);
        };
        let Some(repo) = self.repo(cwd)? else {
            return Ok(None);
        };
        let today = utc_date(now_secs());
        let mut shown = Vec::new();
        let mut fired = 0;
        for i in self.store.open_in_repo(&repo.id)? {
            if fired >= self.cfg.max_per_session {
                break;
            }
            let cue = match Cue::from_stored(&i.cue_kind, i.cue.as_deref()) {
                Ok(c) => c,
                Err(e) => {
                    log!("intention {} has a bad cue: {e}", i.id);
                    continue;
                }
            };
            if !due_at_start(&cue, i.created_session.as_deref(), &s.session_id, &today) {
                continue;
            }
            if self.fire(&i, &s.session_id, &repo.root)? {
                fired += 1;
                if i.arm != "withheld" {
                    shown.push(i);
                }
            }
        }
        Ok(render(&shown, false))
    }

    /// Records a firing; `true` when it is this session's first.
    fn fire(&self, i: &Intention, session: &str, root: &Path) -> Result<bool> {
        let withheld = i.arm == "withheld";
        let root = root.display().to_string();
        match self
            .store
            .fire(&i.id, session, withheld, self.cfg.max_fires, &root)?
        {
            Fired::Again => Ok(false),
            Fired::New { expired } => {
                log!(
                    "intention {} fired {} in {session}{}",
                    i.id,
                    if withheld { "withheld" } else { "shown" },
                    if expired { ", now expired" } else { "" }
                );
                Ok(true)
            }
        }
    }

    /// Place intentions for a finished tool call.
    pub fn on_tool_ended(&self, t: &ToolEnded) -> Option<String> {
        if !self.cfg.enabled {
            return None;
        }
        match self.fire_at_place(t) {
            Ok(block) => block,
            Err(e) => {
                log!("intentions for {} failed: {e:#}", t.tool_use_id);
                None
            }
        }
    }

    fn fire_at_place(&self, t: &ToolEnded) -> Result<Option<String>> {
        if !self.store.any_open()? {
            return Ok(None);
        }
        let Some(cwd) = t.cwd.as_deref() else {
            return Ok(None);
        };
        let Some(repo) = self.repo(cwd)? else {
            return Ok(None);
        };
        let root = repo.root.display().to_string();
        let walked = walked(&t.tool_name, &t.tool_input, &root, cwd);
        if walked.is_empty() {
            return Ok(None);
        }
        let mut shown = Vec::new();
        for i in self.store.open_in_repo(&repo.id)? {
            let Ok(Cue::Place(place)) = Cue::from_stored(&i.cue_kind, i.cue.as_deref()) else {
                continue;
            };
            if place.matches_any(&walked)
                && self.fire(&i, &t.session_id, &repo.root)?
                && i.arm != "withheld"
            {
                shown.push(i);
            }
        }
        Ok(render(&shown, true))
    }

    /// Reads the final message for `later:`, `done:` and `drop:` lines.
    pub fn on_stop(&self, s: &StopRequested) {
        if !(self.cfg.enabled && self.cfg.capture) {
            return;
        }
        if let Err(e) = self.capture(s) {
            log!("intentions at stop of {} failed: {e:#}", s.session_id);
        }
    }

    fn capture(&self, s: &StopRequested) -> Result<()> {
        let Some(msg) = s.last_message.as_deref() else {
            return Ok(());
        };
        let lines = parse_lines(msg);
        if lines.is_empty() {
            return Ok(());
        }
        let repo = match s.cwd.as_deref() {
            Some(cwd) => self.repo(cwd)?,
            None => None,
        };
        for line in lines {
            match line {
                Line::Later { cue, text } => {
                    let Some(repo) = &repo else {
                        log!(
                            "later line in {} outside a git repo: not recorded",
                            s.session_id
                        );
                        continue;
                    };
                    if redact(&text).1 > 0 {
                        log!(
                            "later line in {} looks like it holds a secret: not recorded",
                            s.session_id
                        );
                        continue;
                    }
                    let norm = normalized(&text);
                    let arm = if withheld(&repo.id, &norm, self.cfg.withhold_rate) {
                        "withheld"
                    } else {
                        "shown"
                    };
                    let i = new_intention(&repo.id, &cue, &text, "agent", arm, Some(&s.session_id));
                    if self
                        .store
                        .insert(&i, &norm, &repo.root.display().to_string())?
                    {
                        log!(
                            "intention {} from {} ({arm}, {})",
                            i.id,
                            s.session_id,
                            cue.describe()
                        );
                    }
                }
                Line::Done { id } => self.close_logged(&id, "done", None, &s.session_id)?,
                Line::Drop { id, why } => {
                    self.close_logged(&id, "dropped", why.as_deref(), &s.session_id)?
                }
                Line::Bad { line, why } => {
                    log!(
                        "later line in {} not recorded ({why}): {line}",
                        s.session_id
                    )
                }
            }
        }
        Ok(())
    }

    fn close_logged(&self, id: &str, state: &str, why: Option<&str>, session: &str) -> Result<()> {
        match self.store.close(id, state, why)? {
            Some(_) => log!("intention {id} {state} by {session}"),
            None => log!("{session} closed {id}, which is unknown or already closed"),
        }
        Ok(())
    }

    /// `noesis later add`: checked now, so a typo fails at the prompt.
    pub fn add(&self, n: &NewIntention) -> Result<Intention> {
        let Some(repo) = self.repo(&n.cwd)? else {
            bail!("{} is not in a git repository", n.cwd);
        };
        check_text(&n.text).map_err(|e| anyhow!(e))?;
        if redact(&n.text).1 > 0 {
            bail!("the text looks like it contains a secret");
        }
        let cue = match (&n.on, &n.at) {
            (Some(_), Some(_)) => bail!("give --on or --at, not both"),
            (Some(d), None) => {
                parse_date(d).map_err(|e| anyhow!(e))?;
                Cue::Date(d.clone())
            }
            (None, Some(p)) => Cue::Place(Place::parse(p).map_err(|e| anyhow!(e))?),
            (None, None) => Cue::NextSession,
        };
        let text = n.text.trim().to_string();
        let i = new_intention(&repo.id, &cue, &text, "human", "shown", None);
        if !self
            .store
            .insert(&i, &normalized(&text), &repo.root.display().to_string())?
        {
            bail!("an open intention in this repo already says that");
        }
        log!("intention {} added by the human ({})", i.id, cue.describe());
        self.store
            .get(&i.id)?
            .ok_or_else(|| anyhow!("intention {} vanished", i.id))
    }

    pub fn list(&self, l: &ListIntentions) -> Result<Vec<Intention>> {
        let repo = match l.cwd.as_deref() {
            Some(cwd) => self.repo(cwd)?.map(|r| r.id),
            None => None,
        };
        self.store.list(repo.as_deref(), l.all)
    }

    pub fn close(&self, c: &CloseIntention) -> Result<Option<Intention>> {
        if !matches!(c.state.as_str(), "done" | "dropped") {
            bail!("state must be done or dropped, got {:?}", c.state);
        }
        let r = self.store.close(&c.id, &c.state, c.reason.as_deref())?;
        if r.is_some() {
            log!("intention {} {} by the human", c.id, c.state);
        }
        Ok(r)
    }

    pub fn report(&self, since: i64) -> Result<IntentionReport> {
        let rows = self.store.since(since)?;
        let (firings, sessions) = self.store.firings_since(since)?;
        let mut r = report(&rows, firings, &sessions, now_secs());
        (r.judge_runs, r.judge_failures) = self.store.judge_runs_since(since)?;
        Ok(r)
    }

    /// Runs the judge when the machine is idle, it is due, and something
    /// waits to be judged.
    pub fn judge_if_due(&self) -> Result<Option<JudgeReport>> {
        if !(self.cfg.enabled && self.cfg.judge) {
            return Ok(None);
        }
        let now = now_secs();
        let idle = self.episodes.last_ended_at()?.map_or(true, |t| {
            now - t >= i64::from(self.cfg.judge_idle_minutes) * 60
        });
        let due = self.store.last_judge_run()?.map_or(true, |t| {
            now - t >= i64::from(self.cfg.judge_every_hours) * 3600
        });
        if !(idle && due) || self.store.judgeable(now, JUDGE_WINDOW_SECS)?.is_empty() {
            return Ok(None);
        }
        self.judge(&JudgeRequest { dry_run: false }).map(Some)
    }

    /// `intention.judge`: judges every intention due for it now, one
    /// read-only run per repo. A repo whose run fails is reported and the
    /// others still run.
    pub fn judge(&self, req: &JudgeRequest) -> Result<JudgeReport> {
        let _guard = self
            .judging
            .try_lock()
            .map_err(|_| anyhow!("a judge run is already in progress"))?;
        let now = now_secs();
        let mut by_repo: BTreeMap<String, Vec<Judgeable>> = BTreeMap::new();
        for j in self.store.judgeable(now, JUDGE_WINDOW_SECS)? {
            by_repo
                .entry(j.intention.repo_id.clone())
                .or_default()
                .push(j);
        }
        let mut r = JudgeReport {
            repos: by_repo.len() as u64,
            ..JudgeReport::default()
        };
        let run_dir = self.home.join("intentions-judge").join(now.to_string());
        for (repo_id, items) in by_repo {
            r.asked += items.len() as u64;
            match self.judge_repo(&run_dir, &repo_id, &items) {
                Ok((judged, dropped)) => {
                    r.dropped.extend(dropped);
                    for j in judged {
                        if !req.dry_run {
                            self.store.judge(&j.id, &j.judgment, &j.why)?;
                        }
                        log!("intention {} judged {}: {}", j.id, j.judgment, j.why);
                        r.judged.push(JudgedIntention {
                            id: j.id,
                            judgment: j.judgment,
                            why: j.why,
                        });
                    }
                }
                Err(e) => {
                    log!("judging intentions in {repo_id} failed: {e:#}");
                    r.errors.push(format!("{repo_id}: {e:#}"));
                }
            }
        }
        if !req.dry_run {
            self.store
                .record_judge_run(r.repos, r.judged.len() as u64, r.errors.len() as u64)?;
        }
        Ok(r)
    }

    fn judge_repo(
        &self,
        run_dir: &Path,
        repo_id: &str,
        items: &[Judgeable],
    ) -> Result<(Vec<noesis_intentions::judge::Judgment>, Vec<String>)> {
        let root = items
            .iter()
            .find_map(|j| j.root.clone())
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .ok_or_else(|| anyhow!("no repo root on record that still exists"))?;
        let since = items.iter().map(|j| j.first_fired_at).min().unwrap_or(0);
        let prompts = self.prompts_in(repo_id, since)?;
        let dir = run_dir.join(slug(repo_id));
        fs::create_dir_all(&dir)
            .and_then(|()| private_dir(&dir))
            .with_context(|| format!("create {}", dir.display()))?;
        let (instr, schema, result, log_path) = (
            dir.join("instructions.md"),
            dir.join("schema.json"),
            dir.join("answer.json"),
            dir.join("agent.log"),
        );
        let to_judge: Vec<ToJudge> = items
            .iter()
            .map(|j| ToJudge {
                intention: j.intention.clone(),
                first_fired_at: j.first_fired_at,
            })
            .collect();
        let prompt = judge_instructions(&to_judge, &prompts, &schema.display().to_string());
        write_private(&schema, OUTPUT_SCHEMA)?;
        write_private(&instr, &prompt)?;
        let files = ReviewFiles {
            instructions: &instr,
            schema: &schema,
            result: &result,
        };
        let (cmd, answer_on_stdout) = build_review_command(
            &self.cfg.judge_agent,
            &root,
            &prompt,
            &files,
            "NOESIS_JUDGE",
        )?;
        let log_file =
            File::create(&log_path).with_context(|| format!("create {}", log_path.display()))?;
        let stdout = if answer_on_stdout {
            File::create(&result).with_context(|| format!("create {}", result.display()))?
        } else {
            log_file.try_clone()?
        };
        let timeout = self.cfg.judge_timeout_secs;
        let run = run_agent(
            cmd,
            stdout,
            log_file,
            &log_path,
            Duration::from_secs(timeout),
        )?;
        if run.timed_out {
            bail!(
                "the judge timed out after {timeout}s (log: {})",
                log_path.display()
            );
        }
        if !run.success {
            bail!(
                "the judge exited {} (log: {})",
                run.exit,
                log_path.display()
            );
        }
        let text = fs::read_to_string(&result)
            .with_context(|| format!("read the judge's answer {}", result.display()))?;
        let asked: HashSet<String> = items.iter().map(|j| j.intention.id.clone()).collect();
        parse_judgments(&text, &asked)
            .map_err(|e| anyhow!("invalid answer ({e}); see {}", result.display()))
    }

    /// The human's prompts, redacted, in sessions that worked in the repo
    /// since `since`.
    fn prompts_in(&self, repo_id: &str, since: i64) -> Result<Vec<(i64, String)>> {
        let mut sessions: Vec<String> = Vec::new();
        let mut cwd_repo: HashMap<String, bool> = HashMap::new();
        for row in self.episodes.since(since)? {
            let Some(cwd) = row.cwd else { continue };
            let here = match cwd_repo.get(&cwd) {
                Some(h) => *h,
                None => {
                    let h = self.repo(&cwd)?.is_some_and(|r| r.id == repo_id);
                    cwd_repo.insert(cwd, h);
                    h
                }
            };
            if here && !sessions.contains(&row.session_id) {
                sessions.push(row.session_id);
            }
        }
        let mut out = Vec::new();
        for s in sessions {
            for p in session_prompts(&self.episodes, &self.user_home, &s)? {
                if p.at >= since {
                    out.push((p.at, redact(&p.text).0));
                }
            }
        }
        out.sort();
        Ok(out)
    }
}

/// Checks every few minutes whether the judge is due.
pub fn spawn_judge_scheduler(svc: Arc<IntentionService>) -> thread::JoinHandle<()> {
    thread::spawn(move || loop {
        thread::sleep(SCHEDULER_TICK);
        if let Err(e) = svc.judge_if_due() {
            log!("scheduled intention judge failed: {e:#}");
        }
    })
}

fn new_intention(
    repo_id: &str,
    cue: &Cue,
    text: &str,
    source: &str,
    arm: &str,
    session: Option<&str>,
) -> Intention {
    let (cue_kind, cue) = cue.stored();
    Intention {
        id: IntentionStore::generate_id(),
        repo_id: repo_id.into(),
        cue_kind: cue_kind.into(),
        cue,
        text: text.into(),
        source: source.into(),
        arm: arm.into(),
        state: "open".into(),
        created_session: session.map(str::to_string),
        created_at: 0,
        closed_at: None,
        reason: None,
        fires: 0,
        judgment: None,
        judged_at: None,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process::Command;

    use serde_json::json;

    use super::*;

    struct Fixture {
        _dir: tempfile::TempDir,
        repo: String,
        svc: IntentionService,
    }

    fn fixture(cfg: IntentionsConfig) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir_all(repo.join("docs")).unwrap();
        fs::write(repo.join("docs/guide.md"), "# Guide\n").unwrap();
        fs::write(repo.join("README.md"), "# R\n").unwrap();
        let ok = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap();
        assert!(ok.success());
        let repo = fs::canonicalize(&repo).unwrap().display().to_string();
        let db = dir.path().join("state.db");
        let store = Arc::new(IntentionStore::open(&db).unwrap());
        let episodes = Arc::new(EpisodeStore::open(&db).unwrap());
        let home = dir.path().join("home");
        Fixture {
            svc: IntentionService::new(store, episodes, cfg, home, dir.path().to_path_buf()),
            _dir: dir,
            repo,
        }
    }

    impl Fixture {
        fn start(&self, session: &str) -> Option<String> {
            self.svc.session_start(&SessionStarted {
                session_id: session.into(),
                cwd: Some(self.repo.clone()),
            })
        }

        fn stop(&self, session: &str, msg: &str) {
            self.svc.on_stop(&StopRequested {
                session_id: session.into(),
                prompt_id: Some("p".into()),
                stop_hook_active: false,
                last_message: Some(msg.into()),
                cwd: Some(self.repo.clone()),
            });
        }

        fn read(&self, session: &str, rel: &str) -> Option<String> {
            self.svc.on_tool_ended(&ToolEnded {
                session_id: session.into(),
                prompt_id: Some("p".into()),
                tool_use_id: format!("{session}-{rel}"),
                tool_name: "Read".into(),
                tool_input: json!({ "file_path": format!("{}/{rel}", self.repo) }),
                outcome: "ok".into(),
                exit_code: Some(0),
                output_tail: String::new(),
                duration_ms: None,
                cwd: Some(self.repo.clone()),
                transcript_path: None,
                host: None,
            })
        }

        fn all(&self) -> Vec<Intention> {
            self.svc
                .list(&ListIntentions {
                    cwd: None,
                    all: true,
                })
                .unwrap()
        }

        fn add(&self, on: Option<&str>, at: Option<&str>, text: &str) -> Result<Intention> {
            self.svc.add(&NewIntention {
                cwd: self.repo.clone(),
                on: on.map(str::to_string),
                at: at.map(str::to_string),
                text: text.into(),
            })
        }
    }

    /// A judge that answers `judgment` for every intention it was asked
    /// about, read from its instructions.
    fn judging(judgment: &str) -> IntentionsConfig {
        let script = format!(
            "ids=$(grep -o '^- i-[0-9a-f]*' \"$NOESIS_JUDGE_INSTRUCTIONS\" | cut -c3-)\n\
             out=''\nfor id in $ids; do out=\"$out{{\\\"intention\\\": \\\"$id\\\", \\\"judgment\\\": \\\"{judgment}\\\", \\\"why\\\": \\\"checked\\\"}},\"; done\n\
             printf '{{\"judgments\": [%s]}}' \"${{out%,}}\" > \"$NOESIS_JUDGE_RESULT\""
        );
        IntentionsConfig {
            judge_agent: crate::config::FixerConfig::Command {
                argv: vec!["sh".into(), "-c".into(), script],
            },
            ..shown()
        }
    }

    #[test]
    fn the_judge_closes_done_intentions_on_both_arms() {
        let f = fixture(IntentionsConfig {
            withhold_rate: 0.5,
            ..judging("done")
        });
        // Two agent intentions; with 0.5 at least the draw is exercised.
        f.stop(
            "s1",
            "later: one thing\nlater: another thing\nlater: a third thing",
        );
        f.start("s2");
        let dry = f.svc.judge(&JudgeRequest { dry_run: true }).unwrap();
        assert_eq!(
            (dry.repos, dry.asked, dry.judged.len()),
            (1, 3, 3),
            "{dry:?}"
        );
        assert!(
            f.all().iter().all(|i| i.judgment.is_none()),
            "dry run writes nothing"
        );

        let r = f
            .svc
            .judge_if_due()
            .unwrap()
            .expect("idle, due and work waiting");
        assert!(r.errors.is_empty() && r.dropped.is_empty(), "{r:?}");
        for i in f.all() {
            assert_eq!(
                (i.judgment.as_deref(), i.state.as_str()),
                (Some("done"), "done"),
                "{i:?}"
            );
        }
        // Judged done: nothing left to judge, and not due again so soon.
        assert!(f.svc.judge_if_due().unwrap().is_none());
        let rep = f.svc.report(0).unwrap();
        assert_eq!((rep.judge_runs, rep.judge_failures), (1, 0));
    }

    #[test]
    fn not_done_stays_judgeable_and_a_failed_judge_is_reported() {
        let f = fixture(judging("not-done"));
        f.stop("s1", "later: one thing");
        f.start("s2");
        let r = f.svc.judge(&JudgeRequest { dry_run: false }).unwrap();
        assert_eq!(r.judged[0].judgment, "not-done");
        let i = &f.all()[0];
        assert_eq!(
            (i.judgment.as_deref(), i.state.as_str()),
            (Some("not-done"), "open")
        );
        assert_eq!(
            f.svc.judge(&JudgeRequest { dry_run: true }).unwrap().asked,
            1
        );

        let f = fixture(IntentionsConfig {
            judge_agent: crate::config::FixerConfig::Command {
                argv: vec!["sh".into(), "-c".into(), "exit 4".into()],
            },
            ..shown()
        });
        f.stop("s1", "later: one thing");
        f.start("s2");
        let r = f.svc.judge(&JudgeRequest { dry_run: false }).unwrap();
        assert_eq!(r.errors.len(), 1, "{r:?}");
        assert!(r.errors[0].contains("the judge exited"), "{r:?}");
        assert_eq!(f.svc.report(0).unwrap().judge_failures, 1);
    }

    #[test]
    fn nothing_fired_means_no_judge_run() {
        let f = fixture(judging("done"));
        f.stop("s1", "later: not fired yet");
        assert!(f.svc.judge_if_due().unwrap().is_none());
        let off = fixture(IntentionsConfig {
            judge: false,
            ..judging("done")
        });
        off.stop("s1", "later: x");
        off.start("s2");
        assert!(off.svc.judge_if_due().unwrap().is_none());
    }

    fn shown() -> IntentionsConfig {
        IntentionsConfig {
            withhold_rate: 0.0,
            ..IntentionsConfig::default()
        }
    }

    #[test]
    fn a_later_line_fires_in_the_next_session_once_and_closes_on_done() {
        let f = fixture(shown());
        let first = f.start("s1").unwrap();
        assert!(
            first.starts_with("noesis: when you leave work for later"),
            "{first}"
        );
        f.stop(
            "s1",
            "Done.\nlater: rerun the flaky test\n```\nlater: not this\n```",
        );
        f.stop("s1", "Done.\nlater: Rerun the  flaky test");
        let all = f.all();
        assert_eq!(all.len(), 1, "a repeated line is not added twice");
        let id = all[0].id.clone();
        // Not in the session that wrote it, even when it starts again.
        assert!(!f.start("s1").unwrap().contains(&id));

        let block = f.start("s2").unwrap();
        assert!(block.contains(&format!("- [{id}, written ")), "{block}");
        assert!(
            block.contains("next session] rerun the flaky test"),
            "{block}"
        );
        assert!(!f.start("s2").unwrap().contains(&id), "once per session");

        f.stop("s2", &format!("Fixed it.\ndone: {id}"));
        let i = &f.all()[0];
        assert_eq!((i.state.as_str(), i.fires), ("done", 1));
        assert!(!f.start("s3").unwrap().contains(&id));
        let r = f.svc.report(0).unwrap();
        assert_eq!((r.shown.created, r.shown.fired, r.shown.done), (1, 1, 1));
        assert_eq!(r.shown.done_within_week, 1);
    }

    #[test]
    fn dates_and_places_are_cues() {
        let f = fixture(shown());
        f.stop(
            "s1",
            "later on 2001-01-01: past due\nlater on 2999-01-01: far off\nlater at path:docs/*.md: update the guide",
        );
        let block = f.start("s2").unwrap();
        assert!(
            block.contains("past due") && !block.contains("far off"),
            "{block}"
        );
        assert!(
            !block.contains("update the guide"),
            "places fire on tool calls"
        );
        assert_eq!(f.read("s2", "README.md"), None);
        let at = f.read("s2", "docs/guide.md").unwrap();
        assert!(at.starts_with("noesis intention for this place"), "{at}");
        assert!(at.contains("at path:docs/*.md] update the guide"), "{at}");
        assert_eq!(f.read("s2", "docs/guide.md"), None, "once per session");
    }

    #[test]
    fn withheld_intentions_fire_unseen_and_everything_expires() {
        let f = fixture(IntentionsConfig {
            withhold_rate: 1.0,
            max_fires: 2,
            ..IntentionsConfig::default()
        });
        f.stop("s1", "later: a withheld one");
        let human = f.add(None, None, "a human one").unwrap();
        assert_eq!(human.arm, "shown", "the human's are never withheld");
        let b = f.start("s2").unwrap();
        assert!(
            !b.contains("a withheld one") && b.contains("a human one"),
            "{b}"
        );
        f.start("s3");
        assert!(
            f.all().iter().all(|i| i.state == "expired"),
            "{:?}",
            f.all()
        );
        assert!(!f.start("s4").unwrap().contains("a human one"));
        let r = f.svc.report(0).unwrap();
        assert_eq!((r.withheld.fired, r.withheld.expired), (1, 1));
        assert_eq!((r.human.fired, r.human.expired), (1, 1));
        assert_eq!((r.firings, r.sessions_fired), (4, 2));
        // An expired one can still be closed by the human.
        let closed = f
            .svc
            .close(&CloseIntention {
                id: human.id,
                state: "dropped".into(),
                reason: Some("no longer needed".into()),
            })
            .unwrap()
            .unwrap();
        assert_eq!(closed.reason.as_deref(), Some("no longer needed"));
    }

    #[test]
    fn the_human_add_is_checked_up_front() {
        let f = fixture(shown());
        assert!(f.add(Some("2026-02-30"), None, "x").is_err());
        assert!(f.add(Some("2026-12-03"), Some("path:a"), "x").is_err());
        assert!(f.add(None, Some("nowhere"), "x").is_err());
        assert!(f.add(None, None, &"x".repeat(300)).is_err());
        let i = f
            .add(Some("2026-12-03"), None, "Run the gate eval")
            .unwrap();
        assert_eq!(
            (i.cue_kind.as_str(), i.cue.as_deref()),
            ("date", Some("2026-12-03"))
        );
        assert!(
            f.add(None, None, "run the  gate eval").is_err(),
            "duplicate"
        );
        assert!(f
            .svc
            .close(&CloseIntention {
                id: i.id,
                state: "open".into(),
                reason: None
            })
            .is_err());
    }

    #[test]
    fn off_switches() {
        let f = fixture(IntentionsConfig {
            capture: false,
            ..shown()
        });
        assert_eq!(f.start("s1"), None);
        f.stop("s1", "later: ignored");
        assert!(f.all().is_empty());
        let f = fixture(IntentionsConfig {
            enabled: false,
            ..shown()
        });
        f.add(None, None, "kept but never fired").unwrap();
        assert_eq!(f.start("s2"), None);
    }
}
