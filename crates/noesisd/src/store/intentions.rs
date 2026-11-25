//! IntentionStore: sole owner of the `intentions` and `intention_firings`
//! tables (build item 6, intentions.md). An intention fires at most once
//! per session; after `max_fires` firings it expires.

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use noesis_contracts::Intention;
use noesis_intentions::report::Row;
use rusqlite::{params, Connection, OptionalExtension};

use crate::util::now_secs;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS intentions (
    id              TEXT PRIMARY KEY,
    repo_id         TEXT NOT NULL,
    cue_kind        TEXT NOT NULL,
    cue             TEXT,
    text            TEXT NOT NULL,
    norm            TEXT NOT NULL,
    source          TEXT NOT NULL,
    arm             TEXT NOT NULL,
    state           TEXT NOT NULL,
    created_session TEXT,
    created_at      INTEGER NOT NULL,
    closed_at       INTEGER,
    reason          TEXT,
    fires           INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS intentions_repo ON intentions(repo_id, state);
CREATE TABLE IF NOT EXISTS intention_firings (
    seq          INTEGER PRIMARY KEY AUTOINCREMENT,
    intention_id TEXT NOT NULL,
    session_id   TEXT NOT NULL,
    withheld     INTEGER NOT NULL,
    at           INTEGER NOT NULL,
    UNIQUE(intention_id, session_id)
);
";

const COLUMNS: &str = "id, repo_id, cue_kind, cue, text, source, arm, state, created_session, \
     created_at, closed_at, reason, fires";

fn row_to_intention(r: &rusqlite::Row) -> rusqlite::Result<Intention> {
    Ok(Intention {
        id: r.get(0)?,
        repo_id: r.get(1)?,
        cue_kind: r.get(2)?,
        cue: r.get(3)?,
        text: r.get(4)?,
        source: r.get(5)?,
        arm: r.get(6)?,
        state: r.get(7)?,
        created_session: r.get(8)?,
        created_at: r.get(9)?,
        closed_at: r.get(10)?,
        reason: r.get(11)?,
        fires: r.get::<_, i64>(12)?.max(0) as u32,
    })
}

/// How a firing was recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fired {
    /// First firing in this session; `expired` when it was the last one.
    New { expired: bool },
    /// Already fired in this session.
    Again,
}

pub struct IntentionStore {
    conn: Mutex<Connection>,
}

impl IntentionStore {
    pub fn open(db: &std::path::Path) -> Result<Self> {
        let conn = Connection::open(db).with_context(|| format!("open {}", db.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA).context("migrate intentions")?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| anyhow!("intention store lock poisoned"))
    }

    pub fn generate_id() -> String {
        let hex = uuid::Uuid::new_v4().simple().to_string();
        format!("i-{}", &hex[..6])
    }

    /// Records a new intention unless an open one in the repo has the same
    /// normalized text. `created_at`, `closed_at` and `fires` are ignored.
    pub fn insert(&self, i: &Intention, norm: &str) -> Result<bool> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let dup: Option<String> = tx
            .query_row(
                "SELECT id FROM intentions WHERE repo_id = ?1 AND norm = ?2 AND state = 'open'",
                params![i.repo_id, norm],
                |r| r.get(0),
            )
            .optional()?;
        if dup.is_some() {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO intentions (id, repo_id, cue_kind, cue, text, norm, source, arm, state, \
             created_session, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                i.id,
                i.repo_id,
                i.cue_kind,
                i.cue,
                i.text,
                norm,
                i.source,
                i.arm,
                i.state,
                i.created_session,
                now_secs()
            ],
        )
        .with_context(|| format!("insert intention {}", i.id))?;
        tx.commit()?;
        Ok(true)
    }

    pub fn open_in_repo(&self, repo_id: &str) -> Result<Vec<Intention>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM intentions WHERE repo_id = ?1 AND state = 'open' \
             ORDER BY created_at, id"
        ))?;
        let rows = stmt.query_map(params![repo_id], row_to_intention)?;
        rows.collect::<rusqlite::Result<_>>()
            .context("read open intentions")
    }

    pub fn any_open(&self) -> Result<bool> {
        let conn = self.lock()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM intentions WHERE state = 'open'",
            [],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    /// Open ones (every state with `all`), in one repo or all.
    pub fn list(&self, repo_id: Option<&str>, all: bool) -> Result<Vec<Intention>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM intentions WHERE (?1 IS NULL OR repo_id = ?1) \
             AND (?2 OR state = 'open') ORDER BY created_at, id"
        ))?;
        let rows = stmt.query_map(params![repo_id, all], row_to_intention)?;
        rows.collect::<rusqlite::Result<_>>()
            .context("list intentions")
    }

    pub fn get(&self, id: &str) -> Result<Option<Intention>> {
        let conn = self.lock()?;
        conn.query_row(
            &format!("SELECT {COLUMNS} FROM intentions WHERE id = ?1"),
            params![id],
            row_to_intention,
        )
        .optional()
        .with_context(|| format!("read intention {id}"))
    }

    /// Records a firing in a session, once; the firing that reaches
    /// `max_fires` expires the intention.
    pub fn fire(
        &self,
        id: &str,
        session_id: &str,
        withheld: bool,
        max_fires: u32,
    ) -> Result<Fired> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let n = tx.execute(
            "INSERT OR IGNORE INTO intention_firings (intention_id, session_id, withheld, at) \
             VALUES (?1, ?2, ?3, ?4)",
            params![id, session_id, withheld, now_secs()],
        )?;
        if n == 0 {
            return Ok(Fired::Again);
        }
        tx.execute(
            "UPDATE intentions SET fires = fires + 1 WHERE id = ?1",
            params![id],
        )?;
        let expired = tx.execute(
            "UPDATE intentions SET state = 'expired', closed_at = ?3 \
             WHERE id = ?1 AND state = 'open' AND fires >= ?2",
            params![id, i64::from(max_fires), now_secs()],
        )? == 1;
        tx.commit()
            .with_context(|| format!("record firing of {id}"))?;
        Ok(Fired::New { expired })
    }

    /// Closes an open or expired intention as `done` or `dropped`. `None`
    /// when there is no such intention or it was already closed.
    pub fn close(&self, id: &str, state: &str, reason: Option<&str>) -> Result<Option<Intention>> {
        {
            let conn = self.lock()?;
            let n = conn
                .execute(
                    "UPDATE intentions SET state = ?2, reason = ?3, closed_at = ?4 \
                     WHERE id = ?1 AND state IN ('open', 'expired')",
                    params![id, state, reason, now_secs()],
                )
                .with_context(|| format!("close intention {id}"))?;
            if n == 0 {
                return Ok(None);
            }
        }
        self.get(id)
    }

    /// Intentions created since `since`, each with its first firing.
    pub fn since(&self, since: i64) -> Result<Vec<Row>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS}, (SELECT MIN(at) FROM intention_firings f \
             WHERE f.intention_id = intentions.id) FROM intentions WHERE created_at >= ?1 \
             ORDER BY created_at, id"
        ))?;
        let rows = stmt.query_map(params![since], |r| {
            Ok(Row {
                intention: row_to_intention(r)?,
                first_fired_at: r.get(13)?,
            })
        })?;
        rows.collect::<rusqlite::Result<_>>()
            .context("read intentions")
    }

    /// Firings since `since`, and the sessions they were in.
    pub fn firings_since(&self, since: i64) -> Result<(u64, HashSet<String>)> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare("SELECT session_id FROM intention_firings WHERE at >= ?1")?;
        let sessions: Vec<String> = stmt
            .query_map(params![since], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok((sessions.len() as u64, sessions.into_iter().collect()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn intention(id: &str, text: &str) -> Intention {
        Intention {
            id: id.into(),
            repo_id: "r".into(),
            cue_kind: "next-session".into(),
            cue: None,
            text: text.into(),
            source: "agent".into(),
            arm: "shown".into(),
            state: "open".into(),
            created_session: Some("s0".into()),
            created_at: 0,
            closed_at: None,
            reason: None,
            fires: 0,
        }
    }

    #[test]
    fn duplicates_are_skipped_and_firings_expire_once() {
        let dir = tempfile::tempdir().unwrap();
        let s = IntentionStore::open(&dir.path().join("state.db")).unwrap();
        assert!(s
            .insert(&intention("i-000001", "Run it"), "run it")
            .unwrap());
        assert!(!s
            .insert(&intention("i-000002", "run  it"), "run it")
            .unwrap());
        assert_eq!(
            s.fire("i-000001", "s1", false, 2).unwrap(),
            Fired::New { expired: false }
        );
        assert_eq!(s.fire("i-000001", "s1", false, 2).unwrap(), Fired::Again);
        assert_eq!(
            s.fire("i-000001", "s2", true, 2).unwrap(),
            Fired::New { expired: true }
        );
        let i = s.get("i-000001").unwrap().unwrap();
        assert_eq!((i.state.as_str(), i.fires), ("expired", 2));
        assert!(s.open_in_repo("r").unwrap().is_empty());
        // An expired one can still be closed; a closed one cannot.
        assert!(s.close("i-000001", "done", None).unwrap().is_some());
        assert!(s.close("i-000001", "dropped", None).unwrap().is_none());
        assert!(s.close("i-nope00", "done", None).unwrap().is_none());
        let rows = s.since(0).unwrap();
        assert!(rows[0].first_fired_at.is_some());
        let (n, sessions) = s.firings_since(0).unwrap();
        assert_eq!((n, sessions.len()), (2, 2));
        // With the first closed, the same text may be added again.
        assert!(s
            .insert(&intention("i-000003", "Run it"), "run it")
            .unwrap());
        assert_eq!(s.list(Some("r"), false).unwrap().len(), 1);
        assert_eq!(s.list(None, true).unwrap().len(), 2);
    }
}
