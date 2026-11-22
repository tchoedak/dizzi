//! MemoryStore: sole owner of the `memories`, `surfacings`,
//! `recall_checks` and `sleep_runs` tables (build item 2, D4). A surfacing is one memory selected for one
//! session, shown or withheld; at most one per memory per session. Sleep
//! judges shown surfacings and reshapes memories in one transaction per run.

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use noesis_contracts::Memory;
use noesis_memory::report::Surfaced;
use rusqlite::{params, Connection, OptionalExtension, Row};

use super::add_column_if_missing;
use crate::util::now_secs;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS memories (
    id          TEXT PRIMARY KEY,
    repo_id     TEXT NOT NULL,
    place       TEXT NOT NULL,
    cue         TEXT,
    text        TEXT NOT NULL,
    verifier    TEXT,
    weight      REAL NOT NULL,
    state       TEXT NOT NULL,
    source      TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS memories_repo ON memories(repo_id, state);
CREATE TABLE IF NOT EXISTS surfacings (
    seq               INTEGER PRIMARY KEY AUTOINCREMENT,
    memory_id         TEXT NOT NULL,
    session_id        TEXT NOT NULL,
    prompt_id         TEXT,
    tool_use_id       TEXT NOT NULL,
    arm               TEXT NOT NULL,
    before_first_edit INTEGER,
    chars             INTEGER NOT NULL,
    at                INTEGER NOT NULL,
    judgment          TEXT,
    UNIQUE(memory_id, session_id)
);
CREATE INDEX IF NOT EXISTS surfacings_session ON surfacings(session_id);
CREATE TABLE IF NOT EXISTS recall_checks (
    seq        INTEGER PRIMARY KEY AUTOINCREMENT,
    memory_id  TEXT NOT NULL,
    session_id TEXT NOT NULL,
    held       INTEGER NOT NULL,
    at         INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS recall_checks_at ON recall_checks(at);
CREATE TABLE IF NOT EXISTS sleep_runs (
    id           TEXT PRIMARY KEY,
    started_at   INTEGER NOT NULL,
    finished_at  INTEGER,
    since        INTEGER NOT NULL,
    status       TEXT NOT NULL,
    added        INTEGER NOT NULL DEFAULT 0,
    dropped      INTEGER NOT NULL DEFAULT 0,
    error        TEXT,
    diff_path    TEXT
);
";

const COLUMNS: &str = "m.id, m.repo_id, m.place, m.cue, m.text, m.verifier, m.weight, m.state, \
     m.source, m.created_at, m.evidence, \
     (SELECT COUNT(*) FROM surfacings s WHERE s.memory_id = m.id AND s.arm = 'shown'), \
     (SELECT COUNT(*) FROM surfacings s WHERE s.memory_id = m.id AND s.arm = 'withheld'), \
     m.verify_interval_days, m.next_verify_at, m.merged_into";

/// A shown surfacing sleep has not judged yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShownRow {
    pub seq: i64,
    pub memory_id: String,
    pub session_id: String,
    pub tool_use_id: String,
    pub at: i64,
}

/// Everything one sleep run writes: new memories, reshaped or revised ones
/// (their mutable fields replaced), and judgments of surfacings.
#[derive(Debug, Default)]
pub struct SleepWrite {
    pub inserts: Vec<Memory>,
    pub updates: Vec<Memory>,
    /// Surfacing seq and judgment.
    pub judgments: Vec<(i64, String)>,
}

/// How a sleep run ended.
#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub status: String,
    pub added: usize,
    pub dropped: usize,
    pub error: Option<String>,
    pub diff_path: Option<String>,
}

/// What the store needs to record one surfacing.
#[derive(Debug, Clone)]
pub struct NewSurfacing<'a> {
    pub memory_id: &'a str,
    pub session_id: &'a str,
    pub prompt_id: Option<&'a str>,
    pub tool_use_id: &'a str,
    pub withheld: bool,
    /// `None` for memories not attached to a file.
    pub before_first_edit: Option<bool>,
    pub chars: usize,
}

pub struct MemoryStore {
    conn: Mutex<Connection>,
}

impl MemoryStore {
    /// Opens `db` (shared with the other stores; WAL allows several
    /// connections).
    pub fn open(db: &std::path::Path) -> Result<Self> {
        let conn = Connection::open(db).with_context(|| format!("open {}", db.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA).context("migrate memories")?;
        add_column_if_missing(&conn, "memories", "evidence", "TEXT")?;
        add_column_if_missing(&conn, "memories", "verify_interval_days", "INTEGER")?;
        add_column_if_missing(&conn, "memories", "next_verify_at", "INTEGER")?;
        add_column_if_missing(&conn, "memories", "merged_into", "TEXT")?;
        add_column_if_missing(&conn, "surfacings", "judged_at", "INTEGER")?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| anyhow!("memory store lock poisoned"))
    }

    pub fn generate_id() -> String {
        let hex = uuid::Uuid::new_v4().simple().to_string();
        format!("m-{}", &hex[..6])
    }

    /// Records a new memory; `shown`, `withheld` and `created_at` of `m` are
    /// ignored.
    pub fn insert(&self, m: &Memory) -> Result<()> {
        self.insert_all(std::slice::from_ref(m))
    }

    /// Records memories in one transaction: all of them or none.
    pub fn insert_all(&self, ms: &[Memory]) -> Result<()> {
        self.write_sleep(&SleepWrite {
            inserts: ms.to_vec(),
            ..SleepWrite::default()
        })
    }

    /// Writes a sleep run's changes in one transaction: all or none. An
    /// update or judgment whose row is missing (or already judged) fails
    /// the whole write.
    pub fn write_sleep(&self, w: &SleepWrite) -> Result<()> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let now = now_secs();
        let evidence_json = |m: &Memory| -> Result<Option<String>> {
            Ok((!m.evidence.is_empty())
                .then(|| serde_json::to_string(&m.evidence))
                .transpose()?)
        };
        for m in &w.updates {
            let n = tx
                .execute(
                    "UPDATE memories SET text = ?2, verifier = ?3, weight = ?4, state = ?5, \
                     evidence = ?6, verify_interval_days = ?7, next_verify_at = ?8, \
                     merged_into = ?9, updated_at = ?10 WHERE id = ?1",
                    params![
                        m.id,
                        m.text,
                        m.verifier,
                        m.weight,
                        m.state,
                        evidence_json(m)?,
                        m.verify_interval_days,
                        m.next_verify_at,
                        m.merged_into,
                        now
                    ],
                )
                .with_context(|| format!("update memory {}", m.id))?;
            if n != 1 {
                bail!("memory {} is gone", m.id);
            }
        }
        for (seq, judgment) in &w.judgments {
            let n = tx
                .execute(
                    "UPDATE surfacings SET judgment = ?2, judged_at = ?3 \
                     WHERE seq = ?1 AND judgment IS NULL AND arm = 'shown'",
                    params![seq, judgment, now],
                )
                .with_context(|| format!("judge surfacing {seq}"))?;
            if n != 1 {
                bail!("surfacing {seq} is missing, withheld or already judged");
            }
        }
        for m in &w.inserts {
            let evidence = evidence_json(m)?;
            tx.execute(
                "INSERT INTO memories (id, repo_id, place, cue, text, verifier, weight, state, \
                 source, created_at, updated_at, evidence) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, ?11)",
                params![
                    m.id, m.repo_id, m.place, m.cue, m.text, m.verifier, m.weight, m.state,
                    m.source, now, evidence
                ],
            )
            .with_context(|| format!("insert memory {}", m.id))?;
        }
        tx.commit().context("commit memories")?;
        Ok(())
    }

    /// Shown surfacings since `since` that sleep has not judged, oldest
    /// first.
    pub fn shown_unjudged_since(&self, since: i64) -> Result<Vec<ShownRow>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT seq, memory_id, session_id, tool_use_id, at FROM surfacings \
             WHERE arm = 'shown' AND judgment IS NULL AND at >= ?1 ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![since], |r| {
            Ok(ShownRow {
                seq: r.get(0)?,
                memory_id: r.get(1)?,
                session_id: r.get(2)?,
                tool_use_id: r.get(3)?,
                at: r.get(4)?,
            })
        })?;
        rows.collect::<rusqlite::Result<_>>()
            .context("read unjudged surfacings")
    }

    /// Every surfacing at or after `since`, both arms, oldest first.
    pub fn surfacings_since(&self, since: i64) -> Result<Vec<Surfaced>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT seq, memory_id, session_id, prompt_id, tool_use_id, arm, chars, judgment \
             FROM surfacings WHERE at >= ?1 ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![since], |r| {
            Ok(Surfaced {
                seq: r.get(0)?,
                memory_id: r.get(1)?,
                session_id: r.get(2)?,
                prompt_id: r.get(3)?,
                tool_use_id: r.get(4)?,
                withheld: r.get::<_, String>(5)? == "withheld",
                chars: r.get::<_, i64>(6)?.max(0) as u64,
                judgment: r.get(7)?,
            })
        })?;
        rows.collect::<rusqlite::Result<_>>()
            .context("read surfacings")
    }

    /// Records one verifier check before surfacing (3.6).
    pub fn insert_recall_check(&self, memory_id: &str, session_id: &str, held: bool) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO recall_checks (memory_id, session_id, held, at) VALUES (?1, ?2, ?3, ?4)",
            params![memory_id, session_id, held, now_secs()],
        )
        .with_context(|| format!("record recall check of {memory_id}"))?;
        Ok(())
    }

    /// Recall checks at or after `since`, and how many failed.
    pub fn recall_checks_since(&self, since: i64) -> Result<(u64, u64)> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(held = 0), 0) FROM recall_checks WHERE at >= ?1",
            params![since],
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
        )
        .context("count recall checks")
    }

    pub fn get(&self, id: &str) -> Result<Option<Memory>> {
        let conn = self.lock()?;
        conn.query_row(
            &format!("SELECT {COLUMNS} FROM memories m WHERE m.id = ?1"),
            params![id],
            row_to_memory,
        )
        .optional()
        .with_context(|| format!("read memory {id}"))
    }

    /// Memories of one repo (or all), oldest first.
    pub fn list(&self, repo_id: Option<&str>, include_rejected: bool) -> Result<Vec<Memory>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM memories m WHERE (?1 IS NULL OR m.repo_id = ?1) \
             AND (?2 OR m.state != 'rejected') ORDER BY m.created_at, m.id"
        ))?;
        let rows = stmt.query_map(params![repo_id, include_rejected], row_to_memory)?;
        rows.collect::<rusqlite::Result<_>>()
            .context("list memories")
    }

    /// Memories that may surface in this repo.
    pub fn active(&self, repo_id: &str) -> Result<Vec<Memory>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM memories m WHERE m.repo_id = ?1 \
             AND m.state IN ('active', 'probation')"
        ))?;
        let rows = stmt.query_map(params![repo_id], row_to_memory)?;
        rows.collect::<rusqlite::Result<_>>()
            .context("read active memories")
    }

    /// Whether any memory may surface anywhere: lets the hot path skip all
    /// git work while the store is empty.
    pub fn any_active(&self) -> Result<bool> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM memories WHERE state IN ('active', 'probation'))",
            [],
            |r| r.get(0),
        )
        .context("count active memories")
    }

    /// Returns false when no memory has this id.
    pub fn set_state(&self, id: &str, state: &str) -> Result<bool> {
        let conn = self.lock()?;
        let n = conn
            .execute(
                "UPDATE memories SET state = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, state, now_secs()],
            )
            .with_context(|| format!("set memory {id} {state}"))?;
        Ok(n == 1)
    }

    /// Memories already selected in this session (either arm) and the
    /// characters they used.
    pub fn session_surfacings(&self, session_id: &str) -> Result<(HashSet<String>, usize)> {
        let conn = self.lock()?;
        let mut stmt =
            conn.prepare("SELECT memory_id, chars FROM surfacings WHERE session_id = ?1")?;
        let rows = stmt.query_map(params![session_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        let mut ids = HashSet::new();
        let mut chars = 0usize;
        for row in rows {
            let (id, n) = row.context("read surfacings")?;
            ids.insert(id);
            chars += usize::try_from(n).unwrap_or(0);
        }
        Ok((ids, chars))
    }

    /// Records a surfacing. Returns false if this memory was already
    /// selected in this session (a retried hook); the first record wins.
    pub fn insert_surfacing(&self, s: &NewSurfacing) -> Result<bool> {
        let conn = self.lock()?;
        let n = conn
            .execute(
                "INSERT INTO surfacings (memory_id, session_id, prompt_id, tool_use_id, arm, \
                 before_first_edit, chars, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
                 ON CONFLICT(memory_id, session_id) DO NOTHING",
                params![
                    s.memory_id,
                    s.session_id,
                    s.prompt_id,
                    s.tool_use_id,
                    if s.withheld { "withheld" } else { "shown" },
                    s.before_first_edit,
                    s.chars as i64,
                    now_secs()
                ],
            )
            .with_context(|| format!("insert surfacing of {}", s.memory_id))?;
        Ok(n == 1)
    }

    /// Starts a sleep run.
    pub fn start_run(&self, id: &str, since: i64) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO sleep_runs (id, started_at, since, status) VALUES (?1, ?2, ?3, 'running')",
            params![id, now_secs(), since],
        )
        .with_context(|| format!("start sleep run {id}"))?;
        Ok(())
    }

    pub fn finish_run(&self, id: &str, r: &RunOutcome) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE sleep_runs SET finished_at = ?2, status = ?3, added = ?4, dropped = ?5, \
             error = ?6, diff_path = ?7 WHERE id = ?1",
            params![
                id,
                now_secs(),
                r.status,
                r.added as i64,
                r.dropped as i64,
                r.error,
                r.diff_path
            ],
        )
        .with_context(|| format!("finish sleep run {id}"))?;
        Ok(())
    }

    /// When the last run of any outcome started, for the schedule.
    pub fn last_run_started(&self) -> Result<Option<i64>> {
        let conn = self.lock()?;
        conn.query_row("SELECT MAX(started_at) FROM sleep_runs", [], |r| r.get(0))
            .context("read last sleep run")
    }

    /// Where the next window starts: when the last run that read its window
    /// without failing started. Failed and dry runs do not move it.
    pub fn last_completed_start(&self) -> Result<Option<i64>> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT MAX(started_at) FROM sleep_runs WHERE status IN ('ok', 'nothing')",
            [],
            |r| r.get(0),
        )
        .context("read last completed sleep run")
    }
}

fn row_to_memory(r: &Row) -> rusqlite::Result<Memory> {
    Ok(Memory {
        id: r.get(0)?,
        repo_id: r.get(1)?,
        place: r.get(2)?,
        cue: r.get(3)?,
        text: r.get(4)?,
        verifier: r.get(5)?,
        weight: r.get(6)?,
        state: r.get(7)?,
        source: r.get(8)?,
        created_at: r.get(9)?,
        evidence: match r.get::<_, Option<String>>(10)? {
            Some(json) => serde_json::from_str(&json).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    10,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?,
            None => Vec::new(),
        },
        shown: r.get::<_, i64>(11)? as u64,
        withheld: r.get::<_, i64>(12)? as u64,
        verify_interval_days: r.get(13)?,
        next_verify_at: r.get(14)?,
        merged_into: r.get(15)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem(id: &str, repo: &str) -> Memory {
        Memory {
            id: id.into(),
            repo_id: repo.into(),
            place: "path:a.rs".into(),
            cue: None,
            text: "t".into(),
            verifier: None,
            weight: 1.0,
            state: "active".into(),
            source: "human".into(),
            created_at: 0,
            shown: 0,
            withheld: 0,
            evidence: vec![],
            ..Memory::default()
        }
    }

    fn surfacing<'a>(id: &'a str, session: &'a str, withheld: bool) -> NewSurfacing<'a> {
        NewSurfacing {
            memory_id: id,
            session_id: session,
            prompt_id: Some("p"),
            tool_use_id: "t",
            withheld,
            before_first_edit: Some(true),
            chars: 10,
        }
    }

    #[test]
    fn memories_are_per_repo_and_surface_once_per_session() {
        let dir = tempfile::tempdir().unwrap();
        let s = MemoryStore::open(&dir.path().join("state.db")).unwrap();
        assert!(!s.any_active().unwrap());
        s.insert(&mem("m-1", "r1")).unwrap();
        s.insert(&mem("m-2", "r2")).unwrap();
        assert!(s.any_active().unwrap());
        assert_eq!(s.active("r1").unwrap().len(), 1);
        assert_eq!(s.list(None, false).unwrap().len(), 2);

        assert!(s.insert_surfacing(&surfacing("m-1", "s1", false)).unwrap());
        assert!(
            !s.insert_surfacing(&surfacing("m-1", "s1", true)).unwrap(),
            "once per session"
        );
        assert!(s.insert_surfacing(&surfacing("m-1", "s2", true)).unwrap());
        let (ids, chars) = s.session_surfacings("s1").unwrap();
        assert!(ids.contains("m-1") && chars == 10);
        let m = s.get("m-1").unwrap().unwrap();
        assert_eq!((m.shown, m.withheld), (1, 1));

        assert!(s.set_state("m-1", "rejected").unwrap());
        assert!(!s.set_state("m-9", "rejected").unwrap());
        assert!(s.active("r1").unwrap().is_empty());
        assert_eq!(s.list(Some("r1"), false).unwrap().len(), 0);
        assert_eq!(s.list(Some("r1"), true).unwrap().len(), 1);
    }

    #[test]
    fn probation_memories_surface_and_keep_their_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let s = MemoryStore::open(&dir.path().join("state.db")).unwrap();
        let mut m = mem("m-1", "r1");
        m.state = "probation".into();
        m.evidence = vec!["e:t1".into(), "p:abc:2".into()];
        let mut dup = mem("m-0", "r1");
        dup.text = "same id as the first".into();
        assert!(s.insert_all(&[mem("m-0", "r1"), dup]).is_err());
        assert!(s.list(None, true).unwrap().is_empty(), "all or none");
        s.insert_all(&[m.clone()]).unwrap();
        assert!(s.any_active().unwrap());
        let got = &s.active("r1").unwrap()[0];
        assert_eq!(got.evidence, m.evidence);
    }

    #[test]
    fn a_sleep_write_is_all_or_nothing_and_judges_shown_surfacings_once() {
        let dir = tempfile::tempdir().unwrap();
        let s = MemoryStore::open(&dir.path().join("state.db")).unwrap();
        s.insert(&mem("m-1", "r1")).unwrap();
        s.insert_surfacing(&surfacing("m-1", "s1", false)).unwrap();
        s.insert_surfacing(&surfacing("m-1", "s2", true)).unwrap();
        let shown = s.shown_unjudged_since(0).unwrap();
        assert_eq!(shown.len(), 1, "withheld surfacings are not judged");
        assert_eq!(shown[0].session_id, "s1");
        assert!(s.shown_unjudged_since(now_secs() + 10).unwrap().is_empty());

        let mut m = s.get("m-1").unwrap().unwrap();
        m.weight = 0.5;
        m.state = "stale".into();
        m.verify_interval_days = Some(4);
        m.next_verify_at = Some(99);
        m.merged_into = Some("m-2".into());
        let fresh = mem("m-3", "r1");
        // A missing row fails the whole write.
        let bad = SleepWrite {
            inserts: vec![fresh.clone()],
            updates: vec![m.clone(), mem("m-gone", "r1")],
            judgments: vec![(shown[0].seq, "used".into())],
        };
        assert!(s.write_sleep(&bad).is_err());
        assert!(s.get("m-3").unwrap().is_none());
        assert_eq!(s.get("m-1").unwrap().unwrap().weight, 1.0);
        assert_eq!(s.shown_unjudged_since(0).unwrap().len(), 1);

        let good = SleepWrite {
            inserts: vec![fresh],
            updates: vec![m.clone()],
            judgments: vec![(shown[0].seq, "used".into())],
        };
        s.write_sleep(&good).unwrap();
        let got = s.get("m-1").unwrap().unwrap();
        assert_eq!(
            (
                got.weight,
                got.state.as_str(),
                got.verify_interval_days,
                got.next_verify_at
            ),
            (0.5, "stale", Some(4), Some(99))
        );
        assert_eq!(got.merged_into.as_deref(), Some("m-2"));
        assert!(s.get("m-3").unwrap().is_some());
        assert!(s.shown_unjudged_since(0).unwrap().is_empty());
        let again = SleepWrite {
            judgments: vec![(shown[0].seq, "wrong".into())],
            ..SleepWrite::default()
        };
        assert!(s.write_sleep(&again).is_err(), "judged once");
    }

    #[test]
    fn sleep_runs_set_the_next_window() {
        let dir = tempfile::tempdir().unwrap();
        let s = MemoryStore::open(&dir.path().join("state.db")).unwrap();
        assert_eq!(s.last_run_started().unwrap(), None);
        let outcome = |status: &str| RunOutcome {
            status: status.into(),
            added: 0,
            dropped: 0,
            error: None,
            diff_path: None,
        };
        s.start_run("r1", 0).unwrap();
        s.finish_run("r1", &outcome("failed")).unwrap();
        assert!(s.last_run_started().unwrap().is_some());
        assert_eq!(
            s.last_completed_start().unwrap(),
            None,
            "a failure does not move the window"
        );
        s.start_run("r2", 0).unwrap();
        s.finish_run("r2", &outcome("ok")).unwrap();
        assert!(s.last_completed_start().unwrap().is_some());
    }
}
