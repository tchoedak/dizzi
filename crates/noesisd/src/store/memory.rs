//! MemoryStore: sole owner of the `memories` and `surfacings` tables
//! (build item 2, D4). A surfacing is one memory selected for one session,
//! shown or withheld; at most one per memory per session.

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use noesis_contracts::Memory;
use rusqlite::{params, Connection, OptionalExtension, Row};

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
";

const COLUMNS: &str = "m.id, m.repo_id, m.place, m.cue, m.text, m.verifier, m.weight, m.state, \
     m.source, m.created_at, \
     (SELECT COUNT(*) FROM surfacings s WHERE s.memory_id = m.id AND s.arm = 'shown'), \
     (SELECT COUNT(*) FROM surfacings s WHERE s.memory_id = m.id AND s.arm = 'withheld')";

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
        let conn = self.lock()?;
        let now = now_secs();
        conn.execute(
            "INSERT INTO memories (id, repo_id, place, cue, text, verifier, weight, state, source, \
             created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
            params![
                m.id, m.repo_id, m.place, m.cue, m.text, m.verifier, m.weight, m.state, m.source,
                now
            ],
        )
        .with_context(|| format!("insert memory {}", m.id))?;
        Ok(())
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
            "SELECT {COLUMNS} FROM memories m WHERE m.repo_id = ?1 AND m.state = 'active'"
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
            "SELECT EXISTS(SELECT 1 FROM memories WHERE state = 'active')",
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
        shown: r.get::<_, i64>(10)? as u64,
        withheld: r.get::<_, i64>(11)? as u64,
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
}
