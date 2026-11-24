//! IntentionOrchestrator (build item 6, intentions.md): captures `later:`
//! lines at `Stop`, fires due intentions at session start and on tool calls
//! that walk into their place, and closes them on `done:` / `drop:` lines
//! or from the CLI. The rules live in `noesis-intentions`.
//!
//! Not a safety path: a failure is logged and the session goes on without
//! intentions; it never fails a hook.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Result};
use noesis_contracts::{
    CloseIntention, Intention, IntentionReport, ListIntentions, NewIntention, SessionStarted,
    StopRequested, ToolEnded,
};
use noesis_intentions::report::report;
use noesis_intentions::{
    check_text, due_at_start, normalized, parse_date, parse_lines, render, utc_date, Cue, Line,
    INSTRUCTION,
};
use noesis_memory::place::{walked, Place};
use noesis_memory::surface::withheld;

use crate::config::IntentionsConfig;
use crate::log;
use crate::memory::{resolve_repo, Repo};
use crate::redact::redact;
use crate::store::intentions::{Fired, IntentionStore};
use crate::util::now_secs;

pub struct IntentionService {
    store: Arc<IntentionStore>,
    cfg: IntentionsConfig,
    repos: Mutex<HashMap<String, Option<Repo>>>,
}

impl IntentionService {
    pub fn new(store: Arc<IntentionStore>, cfg: IntentionsConfig) -> Self {
        Self {
            store,
            cfg,
            repos: Mutex::new(HashMap::new()),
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
            if self.fire(&i, &s.session_id)? {
                fired += 1;
                if i.arm != "withheld" {
                    shown.push(i);
                }
            }
        }
        Ok(render(&shown, false))
    }

    /// Records a firing; `true` when it is this session's first.
    fn fire(&self, i: &Intention, session: &str) -> Result<bool> {
        let withheld = i.arm == "withheld";
        match self
            .store
            .fire(&i.id, session, withheld, self.cfg.max_fires)?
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
            if place.matches_any(&walked) && self.fire(&i, &t.session_id)? && i.arm != "withheld" {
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
                    if self.store.insert(&i, &norm)? {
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
        if !self.store.insert(&i, &normalized(&text))? {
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
        Ok(report(&rows, firings, &sessions))
    }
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
        let store = Arc::new(IntentionStore::open(&dir.path().join("state.db")).unwrap());
        Fixture {
            _dir: dir,
            repo,
            svc: IntentionService::new(store, cfg),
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
