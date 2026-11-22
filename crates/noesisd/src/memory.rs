//! MemoryOrchestrator (build item 2, slice 1): adds memories by hand and
//! surfaces them on the tool calls that walk into their place, withholding
//! a random share to measure whether they help. The rules live in the pure
//! `noesis-memory` crate; this module does the IO around them: git, file
//! reads for verifiers, and the stores.

use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Context, Result};
use noesis_contracts::{ListMemories, Memory, NewMemory, ToolEnded};
use noesis_memory::place::{relativize, walked, Place, Walked};
use noesis_memory::proposal::MAX_TEXT_CHARS;
use noesis_memory::repo::normalize_remote;
use noesis_memory::surface::{cue_matches, rank, render, withheld};
use noesis_memory::verifier::Verifier;

use crate::config::MemoryConfig;
use crate::log;
use crate::redact::redact;
use crate::sources::worktree;
use crate::store::episodes::EpisodeStore;
use crate::store::memory::{MemoryStore, NewSurfacing};

/// Weight of a memory the human wrote: the strongest there is.
const HUMAN_WEIGHT: f64 = 1.0;

#[derive(Debug, Clone)]
pub(crate) struct Repo {
    pub root: PathBuf,
    pub id: String,
}

pub struct MemoryService {
    store: Arc<MemoryStore>,
    episodes: Arc<EpisodeStore>,
    cfg: MemoryConfig,
    /// Repo of each cwd seen, so the hot path runs git once per directory.
    repos: Mutex<HashMap<String, Option<Repo>>>,
}

impl MemoryService {
    pub fn new(store: Arc<MemoryStore>, episodes: Arc<EpisodeStore>, cfg: MemoryConfig) -> Self {
        Self {
            store,
            episodes,
            cfg,
            repos: Mutex::new(HashMap::new()),
        }
    }

    /// The memory block for a finished tool call, if any. Not a safety
    /// path: a failure is logged and the call gets no memory, it never
    /// fails the episode.
    pub fn on_tool_ended(&self, t: &ToolEnded) -> Option<String> {
        match self.surface(t) {
            Ok(block) => block,
            Err(e) => {
                log!("memory for {} failed: {e:#}", t.tool_use_id);
                None
            }
        }
    }

    fn surface(&self, t: &ToolEnded) -> Result<Option<String>> {
        if !self.cfg.surface || !self.store.any_active()? {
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

        let mut candidates = Vec::new();
        for m in self.store.active(&repo.id)? {
            let place = match Place::parse(&m.place) {
                Ok(p) => p,
                Err(e) => {
                    log!("memory {} has a bad place {:?}: {e}", m.id, m.place);
                    continue;
                }
            };
            if !place.matches_any(&walked) {
                continue;
            }
            match cue_matches(m.cue.as_deref(), &t.output_tail) {
                Ok(true) => candidates.push((m, place)),
                Ok(false) => {}
                Err(e) => log!("memory {} has a bad cue: {e}", m.id),
            }
        }
        if candidates.is_empty() {
            return Ok(None);
        }
        let mut memories: Vec<Memory> = candidates.iter().map(|(m, _)| m.clone()).collect();
        rank(&mut memories);

        let (seen, mut chars) = self.store.session_surfacings(&t.session_id)?;
        let max_chars = self.cfg.max_chars_per_session as usize;
        let mut edited: Option<Vec<Walked>> = None;
        let mut selected = 0usize;
        let mut shown: Vec<Memory> = Vec::new();
        for m in memories {
            if selected >= self.cfg.max_per_call as usize {
                break;
            }
            let len = m.text.chars().count();
            if seen.contains(&m.id) || chars + len > max_chars {
                continue;
            }
            if self.cfg.verify_on_recall && !self.still_holds(&m, &repo.root, &t.session_id)? {
                continue;
            }
            let place = candidates
                .iter()
                .find(|(c, _)| c.id == m.id)
                .map(|(_, p)| p)
                .ok_or_else(|| anyhow!("candidate {} lost", m.id))?;
            let before_first_edit = if place.is_path() {
                let edited = match &edited {
                    Some(e) => e,
                    None => edited.insert(self.edited_paths(&t.session_id, &root, cwd)?),
                };
                Some(!place.matches_any(edited))
            } else {
                None
            };
            let is_withheld = withheld(&t.session_id, &m.id, self.cfg.withhold_rate);
            let recorded = self.store.insert_surfacing(&NewSurfacing {
                memory_id: &m.id,
                session_id: &t.session_id,
                prompt_id: t.prompt_id.as_deref(),
                tool_use_id: &t.tool_use_id,
                withheld: is_withheld,
                before_first_edit,
                chars: len,
            })?;
            // A retried hook: the first record decided this memory's arm.
            if !recorded {
                continue;
            }
            selected += 1;
            chars += len;
            log!(
                "memory {} {} on {} ({})",
                m.id,
                if is_withheld { "withheld" } else { "shown" },
                t.tool_use_id,
                m.place
            );
            if !is_withheld {
                shown.push(m);
            }
        }
        Ok(render(&shown))
    }

    /// Re-checks a memory before it surfaces (3.6). A failed check marks it
    /// stale. An unreadable file is an error, not a verdict.
    /// Each check is recorded for the stale rate.
    fn still_holds(&self, m: &Memory, root: &Path, session_id: &str) -> Result<bool> {
        let Some(spec) = m.verifier.as_deref() else {
            return Ok(true);
        };
        let held = match Verifier::parse(spec) {
            Ok(v) => holds(&v, root)?,
            Err(e) => {
                log!("memory {} has a bad verifier {spec:?}: {e}", m.id);
                false
            }
        };
        self.store.insert_recall_check(&m.id, session_id, held)?;
        if held {
            return Ok(true);
        }
        self.store.set_state(&m.id, "stale")?;
        log!("memory {} is stale: {spec} no longer holds", m.id);
        Ok(false)
    }

    /// Paths this session has edited so far, repo-relative.
    fn edited_paths(&self, session_id: &str, root: &str, cwd: &str) -> Result<Vec<Walked>> {
        let mut out = Vec::new();
        for summary in self.episodes.edit_summaries(session_id)? {
            // Edits store their path; Codex patches store their paths
            // space-separated.
            let paths = if summary.starts_with('/') {
                vec![summary]
            } else {
                summary.split_whitespace().map(str::to_string).collect()
            };
            for p in paths {
                if let Some(rel) = relativize(&p, root, cwd) {
                    out.push(Walked::Path(rel));
                }
            }
        }
        Ok(out)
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

    /// `noesis memory add`: validates everything now, so a typo fails at
    /// the prompt instead of silently never matching.
    pub fn add(&self, n: &NewMemory) -> Result<Memory> {
        let repo = resolve_repo(Path::new(&n.cwd))?
            .ok_or_else(|| anyhow!("{} is not inside a git repository", n.cwd))?;
        let place = Place::parse(n.place.trim()).map_err(|e| anyhow!(e))?;
        if let Place::Path(pattern) = &place {
            let files = worktree::files(&repo.root)?;
            if !files
                .iter()
                .any(|f| noesis_memory::place::glob_match(pattern, f))
            {
                bail!(
                    "place {} matches no file in {} (paths are relative to the repo root)",
                    place.render(),
                    repo.root.display()
                );
            }
        }
        let cue = n.cue.as_deref().map(str::trim).filter(|c| !c.is_empty());
        if let Some(c) = cue {
            cue_matches(Some(c), "").map_err(|e| anyhow!("bad cue: {e}"))?;
        }
        let text = n.text.trim();
        if text.is_empty() {
            bail!("memory text is empty");
        }
        let len = text.chars().count();
        if len > MAX_TEXT_CHARS {
            bail!("memory text is {len} characters; the limit is {MAX_TEXT_CHARS}");
        }
        if redact(text).1 > 0 {
            bail!("memory text looks like it contains a secret; memories never store secrets");
        }
        let verifier = n
            .verifier
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty());
        if let Some(spec) = verifier {
            let v = Verifier::parse(spec).map_err(|e| anyhow!(e))?;
            if !holds(&v, &repo.root)? {
                bail!("verifier {spec} does not hold now, so the memory would start stale");
            }
        }
        let m = Memory {
            id: MemoryStore::generate_id(),
            repo_id: repo.id,
            place: place.render(),
            cue: cue.map(str::to_string),
            text: text.to_string(),
            verifier: verifier.map(str::to_string),
            weight: HUMAN_WEIGHT,
            state: "active".into(),
            source: "human".into(),
            created_at: 0,
            shown: 0,
            withheld: 0,
            evidence: vec![],
            ..Memory::default()
        };
        self.store.insert(&m)?;
        log!("memory {} added at {} in {}", m.id, m.place, m.repo_id);
        self.get(&m.id)?
            .ok_or_else(|| anyhow!("memory {} vanished after insert", m.id))
    }

    pub fn list(&self, l: &ListMemories) -> Result<Vec<Memory>> {
        let repo_id = match l.cwd.as_deref() {
            Some(cwd) => Some(
                resolve_repo(Path::new(cwd))?
                    .ok_or_else(|| anyhow!("{cwd} is not inside a git repository"))?
                    .id,
            ),
            None => None,
        };
        self.store.list(repo_id.as_deref(), l.include_rejected)
    }

    pub fn get(&self, id: &str) -> Result<Option<Memory>> {
        self.store.get(id)
    }

    /// The human's veto: a rejected memory never surfaces again.
    pub fn reject(&self, id: &str) -> Result<Option<Memory>> {
        if !self.store.set_state(id, "rejected")? {
            return Ok(None);
        }
        log!("memory {id} rejected");
        self.store.get(id)
    }
}

pub(crate) fn resolve_repo(cwd: &Path) -> Result<Option<Repo>> {
    let Some(root) = worktree::repo_root(cwd)? else {
        return Ok(None);
    };
    let id = match worktree::origin_url(&root)? {
        Some(url) => normalize_remote(&url),
        None => root.display().to_string(),
    };
    Ok(Some(Repo { root, id }))
}

pub(crate) fn holds(v: &Verifier, root: &Path) -> Result<bool> {
    let path = root.join(v.path());
    let contents = match fs::read_to_string(&path) {
        Ok(c) => Some(c),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    Ok(v.holds(contents.as_deref()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::episodes::NewEpisode;
    use serde_json::{json, Value};
    use std::process::Command;

    struct Fixture {
        _dir: tempfile::TempDir,
        repo: PathBuf,
        episodes: Arc<EpisodeStore>,
        svc: MemoryService,
    }

    fn fixture(cfg: MemoryConfig) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir_all(repo.join("src/store")).unwrap();
        fs::write(repo.join("src/store/db.rs"), "pub fn migrate() {}\n").unwrap();
        fs::write(repo.join("src/lib.rs"), "mod store;\n").unwrap();
        let ok = Command::new("sh")
            .arg("-c")
            .arg("git init -q && git remote add origin git@github.com:Org/Thing.git")
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap()
            .success();
        assert!(ok);
        // Canonical, as git reports it (macOS tempdirs sit behind a symlink).
        let repo = fs::canonicalize(&repo).unwrap();
        let db = dir.path().join("state.db");
        let episodes = Arc::new(EpisodeStore::open(&db).unwrap());
        let svc = MemoryService::new(
            Arc::new(MemoryStore::open(&db).unwrap()),
            episodes.clone(),
            cfg,
        );
        Fixture {
            _dir: dir,
            repo,
            episodes,
            svc,
        }
    }

    fn all_shown() -> MemoryConfig {
        MemoryConfig {
            withhold_rate: 0.0,
            ..MemoryConfig::default()
        }
    }

    impl Fixture {
        fn add(&self, place: &str, text: &str) -> Result<Memory> {
            self.add_full(place, None, text, None)
        }

        fn add_full(
            &self,
            place: &str,
            cue: Option<&str>,
            text: &str,
            verifier: Option<&str>,
        ) -> Result<Memory> {
            self.svc.add(&NewMemory {
                cwd: self.repo.display().to_string(),
                place: place.into(),
                cue: cue.map(str::to_string),
                text: text.into(),
                verifier: verifier.map(str::to_string),
            })
        }

        fn call(
            &self,
            session: &str,
            id: &str,
            tool: &str,
            input: Value,
            output: &str,
        ) -> Option<String> {
            let t = ToolEnded {
                session_id: session.into(),
                prompt_id: Some("p".into()),
                tool_use_id: id.into(),
                tool_name: tool.into(),
                tool_input: input,
                outcome: "ok".into(),
                exit_code: None,
                output_tail: output.into(),
                duration_ms: None,
                cwd: Some(self.repo.display().to_string()),
                transcript_path: None,
                host: None,
            };
            self.svc.on_tool_ended(&t)
        }

        fn read(&self, session: &str, id: &str, rel: &str) -> Option<String> {
            let path = self.repo.join(rel).display().to_string();
            self.call(session, id, "Read", json!({"file_path": path}), "")
        }
    }

    #[test]
    fn adding_validates_everything_up_front() {
        let f = fixture(all_shown());
        let m = f
            .add("path:src/store/*.rs", "Schema changes need a migration.")
            .unwrap();
        assert_eq!(m.repo_id, "github.com/org/thing");
        assert_eq!(
            (m.state.as_str(), m.source.as_str(), m.weight),
            ("active", "human", 1.0)
        );
        assert!(m.id.starts_with("m-"));

        let err = |r: Result<Memory>| format!("{:#}", r.unwrap_err());
        assert!(err(f.add("path:src/nope.rs", "x")).contains("matches no file"));
        assert!(err(f.add("src/lib.rs", "x")).contains("must start with"));
        assert!(err(f.add("path:src/lib.rs", "  ")).contains("empty"));
        assert!(err(f.add("path:src/lib.rs", &"x".repeat(281))).contains("limit is 280"));
        let secret = format!("token ghp_{}", "a".repeat(36));
        assert!(err(f.add("path:src/lib.rs", &secret)).contains("secret"));
        assert!(err(f.add_full("path:src/lib.rs", Some("("), "x", None)).contains("bad cue"));
        assert!(err(f.add_full(
            "path:src/lib.rs",
            None,
            "x",
            Some("contains:src/lib.rs:nothing")
        ))
        .contains("does not hold now"));
        let outside = f.svc.add(&NewMemory {
            cwd: "/".into(),
            place: "path:x".into(),
            cue: None,
            text: "x".into(),
            verifier: None,
        });
        assert!(err(outside).contains("not inside a git repository"));
    }

    #[test]
    fn a_memory_surfaces_once_per_session_where_it_is_attached() {
        let f = fixture(all_shown());
        let m = f
            .add("path:src/store/*.rs", "Schema changes need a migration.")
            .unwrap();
        assert_eq!(f.read("s1", "t0", "src/lib.rs"), None, "another place");
        let block = f.read("s1", "t1", "src/store/db.rs").unwrap();
        assert_eq!(
            block,
            format!(
                "noesis memory (from earlier work in this repo):\n- Schema changes need a migration. [{}, path:src/store/*.rs]",
                m.id
            )
        );
        assert_eq!(f.read("s1", "t2", "src/store/db.rs"), None, "habituated");
        assert!(
            f.read("s2", "t3", "src/store/db.rs").is_some(),
            "a new session"
        );
        // Read through the shell, from a subdirectory.
        let sub = f.repo.join("src").display().to_string();
        let t = ToolEnded {
            cwd: Some(sub),
            ..ToolEnded {
                session_id: "s3".into(),
                prompt_id: None,
                tool_use_id: "t4".into(),
                tool_name: "Bash".into(),
                tool_input: json!({"command": "rtk sed -n 1,20p store/db.rs"}),
                outcome: "ok".into(),
                exit_code: None,
                output_tail: String::new(),
                duration_ms: None,
                cwd: None,
                transcript_path: None,
                host: None,
            }
        };
        assert!(f.svc.on_tool_ended(&t).is_some());
        assert_eq!(f.svc.get(&m.id).unwrap().unwrap().shown, 3);
    }

    #[test]
    fn commands_and_cues_select_memories() {
        let f = fixture(all_shown());
        f.add_full(
            "cmd:cargo test",
            Some("database is locked"),
            "Stop noesisd before tests.",
            None,
        )
        .unwrap();
        let bash = |s: &str, id: &str, out: &str| {
            f.call(
                s,
                id,
                "Bash",
                json!({"command": "rtk cargo test -p x"}),
                out,
            )
        };
        assert_eq!(bash("s1", "t1", "ok"), None, "cue does not match");
        assert!(bash("s1", "t2", "Error: Database is locked").is_some());
    }

    #[test]
    fn budgets_bound_what_one_call_and_one_session_get() {
        let f = fixture(MemoryConfig {
            withhold_rate: 0.0,
            max_per_call: 2,
            max_chars_per_session: 25,
            ..MemoryConfig::default()
        });
        for t in ["first ten.", "second te.", "third ten."] {
            f.add("path:src/lib.rs", t).unwrap();
        }
        let block = f.read("s1", "t1", "src/lib.rs").unwrap();
        assert_eq!(block.lines().count(), 3, "two memories: {block}");
        assert_eq!(
            f.read("s1", "t2", "src/lib.rs"),
            None,
            "the session budget is spent"
        );
    }

    #[test]
    fn a_memory_that_no_longer_holds_goes_stale_instead_of_surfacing() {
        let f = fixture(all_shown());
        let m = f
            .add_full(
                "path:src/store/db.rs",
                None,
                "Call migrate() on open.",
                Some("contains:src/store/db.rs:fn migrate"),
            )
            .unwrap();
        fs::write(f.repo.join("src/store/db.rs"), "pub fn open() {}\n").unwrap();
        assert_eq!(f.read("s1", "t1", "src/store/db.rs"), None);
        assert_eq!(f.svc.get(&m.id).unwrap().unwrap().state, "stale");
        assert!(!f.svc.store.any_active().unwrap());
    }

    #[test]
    fn withheld_memories_are_recorded_but_not_shown() {
        let f = fixture(MemoryConfig {
            withhold_rate: 1.0,
            ..MemoryConfig::default()
        });
        let m = f.add("path:src/lib.rs", "x").unwrap();
        assert_eq!(f.read("s1", "t1", "src/lib.rs"), None);
        let m = f.svc.get(&m.id).unwrap().unwrap();
        assert_eq!((m.shown, m.withheld), (0, 1));
    }

    #[test]
    fn surfacings_record_whether_the_place_was_already_edited() {
        let f = fixture(all_shown());
        f.add("path:src/lib.rs", "a").unwrap();
        f.add("path:src/store/db.rs", "b").unwrap();
        f.episodes
            .insert(&NewEpisode {
                id: "e1".into(),
                session_id: "s1".into(),
                prompt_id: Some("p".into()),
                cwd: None,
                tool: "Edit".into(),
                summary: f.repo.join("src/lib.rs").display().to_string(),
                kind: "edit".into(),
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
            })
            .unwrap();
        f.call(
            "s1",
            "t1",
            "Bash",
            json!({"command": "cat src/lib.rs src/store/db.rs"}),
            "",
        )
        .unwrap();
        let conn = rusqlite::Connection::open(f._dir.path().join("state.db")).unwrap();
        let mut rows: Vec<(String, Option<bool>)> = conn
            .prepare("SELECT m.place, s.before_first_edit FROM surfacings s JOIN memories m ON m.id = s.memory_id ORDER BY m.place")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        rows.sort();
        assert_eq!(
            rows,
            vec![
                ("path:src/lib.rs".into(), Some(false)),
                ("path:src/store/db.rs".into(), Some(true)),
            ]
        );
    }

    #[test]
    fn surfacing_respects_its_flag_and_rejection() {
        let f = fixture(MemoryConfig {
            surface: false,
            ..all_shown()
        });
        f.add("path:src/lib.rs", "x").unwrap();
        assert_eq!(f.read("s1", "t1", "src/lib.rs"), None);

        let f = fixture(all_shown());
        let m = f.add("path:src/lib.rs", "x").unwrap();
        assert_eq!(f.svc.reject(&m.id).unwrap().unwrap().state, "rejected");
        assert_eq!(f.svc.reject("m-none").unwrap(), None);
        assert_eq!(f.read("s1", "t1", "src/lib.rs"), None);
    }
}
