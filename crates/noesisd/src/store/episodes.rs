//! EpisodeLogStore: sole owner of the `episodes`, `stops` and
//! `session_state` tables (inspiration 3.1, decision D4). One row per
//! finished tool call, keyed by the host's tool_use_id, and one per evidence
//! gate decision at `Stop`.

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use noesis_contracts::{Episode, StopRecord};
use rusqlite::{params, Connection, OptionalExtension, Row};

use super::add_column_if_missing;
use crate::util::now_secs;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS episodes (
    seq            INTEGER PRIMARY KEY AUTOINCREMENT,
    id             TEXT NOT NULL UNIQUE,
    session_id     TEXT NOT NULL,
    prompt_id      TEXT,
    cwd            TEXT,
    tool           TEXT NOT NULL,
    summary        TEXT NOT NULL,
    kind           TEXT NOT NULL,
    verify_class   TEXT,
    outcome        TEXT NOT NULL,
    exit_code      INTEGER,
    output_tail    TEXT,
    duration_ms    INTEGER,
    prediction     TEXT,
    verdict        TEXT,
    verdict_detail TEXT,
    ended_at       INTEGER NOT NULL,
    tree_fp        TEXT,
    tree_root      TEXT,
    tree_base      TEXT
);
CREATE INDEX IF NOT EXISTS episodes_turn ON episodes(session_id, prompt_id, seq);
CREATE TABLE IF NOT EXISTS stops (
    seq            INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id     TEXT NOT NULL,
    prompt_id      TEXT,
    after_seq      INTEGER NOT NULL,
    decision       TEXT NOT NULL,
    reason         TEXT NOT NULL,
    unverified     INTEGER NOT NULL,
    declared       INTEGER,
    at             INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS stops_at ON stops(at);
CREATE TABLE IF NOT EXISTS session_state (
    session_id      TEXT PRIMARY KEY,
    mismatch_class  TEXT,
    mismatch_streak INTEGER NOT NULL DEFAULT 0,
    updated_at      INTEGER NOT NULL
);
";

const COLUMNS: &str = "id, seq, session_id, prompt_id, tool, summary, kind, verify_class, \
                       outcome, exit_code, duration_ms, prediction, verdict, verdict_detail, ended_at, tree_fp, \
                       tree_root, tree_base";

/// What the store needs to record one episode.
#[derive(Debug, Clone)]
pub struct NewEpisode {
    pub id: String,
    pub session_id: String,
    pub prompt_id: Option<String>,
    pub cwd: Option<String>,
    pub tool: String,
    pub summary: String,
    pub kind: String,
    pub verify_class: Option<String>,
    pub outcome: String,
    pub exit_code: Option<i32>,
    pub output_tail: String,
    pub duration_ms: Option<u64>,
    pub prediction: Option<String>,
    pub verdict: Option<String>,
    pub verdict_detail: Option<String>,
    pub tree_fp: Option<String>,
    pub tree_root: Option<String>,
    pub tree_base: Option<String>,
    pub transcript_path: Option<String>,
    /// `codex`, or `None` for Claude Code.
    pub host: Option<String>,
}

/// An episode with everything the sleep digest reads.
#[derive(Debug, Clone)]
pub struct EpisodeRow {
    pub id: String,
    pub seq: i64,
    pub session_id: String,
    pub cwd: Option<String>,
    pub tool: String,
    pub summary: String,
    pub kind: String,
    pub verify_class: Option<String>,
    pub outcome: String,
    pub output_tail: String,
    pub prediction: Option<String>,
    pub verdict: Option<String>,
    pub verdict_detail: Option<String>,
    pub ended_at: i64,
    pub transcript_path: Option<String>,
    pub host: Option<String>,
}

pub struct EpisodeStore {
    conn: Mutex<Connection>,
}

impl EpisodeStore {
    /// Opens `db` (shared with FeedbackStore; WAL allows both connections).
    pub fn open(db: &std::path::Path) -> Result<Self> {
        let conn = Connection::open(db).with_context(|| format!("open {}", db.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA).context("migrate episodes")?;
        for column in [
            "tree_fp",
            "tree_root",
            "tree_base",
            "transcript_path",
            "host",
        ] {
            add_column_if_missing(&conn, "episodes", column, "TEXT")?;
        }
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| anyhow!("episode store lock poisoned"))
    }

    /// Records an episode. Returns false if one with this id already exists
    /// (a host retried the hook); the first record wins.
    pub fn insert(&self, e: &NewEpisode) -> Result<bool> {
        let conn = self.lock()?;
        let n = conn
            .execute(
                "INSERT INTO episodes (id, session_id, prompt_id, cwd, tool, summary, kind, \
                 verify_class, outcome, exit_code, output_tail, duration_ms, prediction, verdict, \
                 verdict_detail, ended_at, tree_fp, tree_root, tree_base, transcript_path, host) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, \
                 ?18, ?19, ?20, ?21) \
                 ON CONFLICT(id) DO NOTHING",
                params![
                    e.id,
                    e.session_id,
                    e.prompt_id,
                    e.cwd,
                    e.tool,
                    e.summary,
                    e.kind,
                    e.verify_class,
                    e.outcome,
                    e.exit_code,
                    e.output_tail,
                    e.duration_ms.map(|d| d as i64),
                    e.prediction,
                    e.verdict,
                    e.verdict_detail,
                    now_secs(),
                    e.tree_fp,
                    e.tree_root,
                    e.tree_base,
                    e.transcript_path,
                    e.host
                ],
            )
            .with_context(|| format!("insert episode {}", e.id))?;
        Ok(n == 1)
    }

    /// Episodes of one turn (same session and prompt), oldest first.
    pub fn turn(&self, session_id: &str, prompt_id: Option<&str>) -> Result<Vec<Episode>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM episodes WHERE session_id = ?1 AND prompt_id IS ?2 ORDER BY seq"
        ))?;
        let rows = stmt.query_map(params![session_id, prompt_id], row_to_episode)?;
        rows.collect::<rusqlite::Result<_>>()
            .context("read turn episodes")
    }

    /// Records one gate decision. `at` and `after_seq` are filled in here.
    pub fn insert_stop(&self, s: &StopRecord) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO stops (session_id, prompt_id, after_seq, decision, reason, unverified, \
             declared, at) VALUES (?1, ?2, \
             (SELECT COALESCE(MAX(seq), 0) FROM episodes WHERE session_id = ?1 AND prompt_id IS ?2), \
             ?3, ?4, ?5, ?6, ?7)",
            params![
                s.session_id,
                s.prompt_id,
                s.decision,
                s.reason,
                s.unverified,
                s.declared,
                now_secs()
            ],
        )
        .with_context(|| format!("insert stop for {}", s.session_id))?;
        Ok(())
    }

    /// Gate decisions at or after `since` (unix seconds), oldest first.
    pub fn stops_since(&self, since: i64) -> Result<Vec<StopRecord>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT session_id, prompt_id, after_seq, decision, reason, unverified, declared, at \
             FROM stops WHERE at >= ?1 ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![since], row_to_stop)?;
        rows.collect::<rusqlite::Result<_>>().context("read stops")
    }

    /// One turn's gate decisions, oldest first.
    pub fn turn_stops(&self, session_id: &str, prompt_id: Option<&str>) -> Result<Vec<StopRecord>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT session_id, prompt_id, after_seq, decision, reason, unverified, declared, at \
             FROM stops WHERE session_id = ?1 AND prompt_id IS ?2 ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![session_id, prompt_id], row_to_stop)?;
        rows.collect::<rusqlite::Result<_>>()
            .context("read turn stops")
    }

    /// A session's episodes that ended at or after `at`, in order.
    pub fn session_after(&self, session_id: &str, at: i64) -> Result<Vec<Episode>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM episodes WHERE session_id = ?1 AND ended_at >= ?2 ORDER BY seq"
        ))?;
        let rows = stmt.query_map(params![session_id, at], row_to_episode)?;
        rows.collect::<rusqlite::Result<_>>()
            .context("read session episodes")
    }

    /// The transcript path a session's episodes carry, if any.
    pub fn transcript_path(&self, session_id: &str) -> Result<Option<String>> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT transcript_path FROM episodes WHERE session_id = ?1 \
             AND transcript_path IS NOT NULL ORDER BY seq DESC LIMIT 1",
            params![session_id],
            |r| r.get(0),
        )
        .optional()
        .with_context(|| format!("read transcript path of {session_id}"))
    }

    /// Episodes that ended at or after `since`, oldest first.
    pub fn since(&self, since: i64) -> Result<Vec<EpisodeRow>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, seq, session_id, cwd, tool, summary, kind, verify_class, outcome, \
             COALESCE(output_tail, ''), prediction, verdict, verdict_detail, ended_at, \
             transcript_path, host FROM episodes WHERE ended_at >= ?1 ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![since], |r| {
            Ok(EpisodeRow {
                id: r.get(0)?,
                seq: r.get(1)?,
                session_id: r.get(2)?,
                cwd: r.get(3)?,
                tool: r.get(4)?,
                summary: r.get(5)?,
                kind: r.get(6)?,
                verify_class: r.get(7)?,
                outcome: r.get(8)?,
                output_tail: r.get(9)?,
                prediction: r.get(10)?,
                verdict: r.get(11)?,
                verdict_detail: r.get(12)?,
                ended_at: r.get(13)?,
                transcript_path: r.get(14)?,
                host: r.get(15)?,
            })
        })?;
        rows.collect::<rusqlite::Result<_>>()
            .context("read episodes since")
    }

    /// When the latest episode ended: how long the machine has been idle.
    pub fn last_ended_at(&self) -> Result<Option<i64>> {
        let conn = self.lock()?;
        conn.query_row("SELECT MAX(ended_at) FROM episodes", [], |r| r.get(0))
            .context("read last episode time")
    }

    /// Summaries of a session's edit episodes (their paths), oldest first.
    pub fn edit_summaries(&self, session_id: &str) -> Result<Vec<String>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT summary FROM episodes WHERE session_id = ?1 AND kind = 'edit' ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![session_id], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>()
            .context("read edit summaries")
    }

    /// Most recent episodes, newest first, optionally for one session.
    pub fn recent(&self, session_id: Option<&str>, limit: u32) -> Result<Vec<Episode>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM episodes WHERE ?1 IS NULL OR session_id = ?1 \
             ORDER BY seq DESC LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![session_id, limit], row_to_episode)?;
        rows.collect::<rusqlite::Result<_>>()
            .context("read recent episodes")
    }

    /// Updates the consecutive-mismatch streak for a session and returns it.
    /// A mismatch on `class` extends the streak if it is the same class,
    /// otherwise starts a new one; a match on `class` resets it.
    pub fn record_verdict(&self, session_id: &str, class: &str, mismatch: bool) -> Result<u32> {
        let conn = self.lock()?;
        let current: Option<(Option<String>, u32)> = conn
            .query_row(
                "SELECT mismatch_class, mismatch_streak FROM session_state WHERE session_id = ?1",
                params![session_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let (prev_class, prev_streak) = current.unwrap_or((None, 0));
        let same = prev_class.as_deref() == Some(class);
        let (new_class, streak) = match (mismatch, same) {
            (true, true) => (Some(class.to_string()), prev_streak + 1),
            (true, false) => (Some(class.to_string()), 1),
            (false, true) => (None, 0),
            (false, false) => (prev_class, prev_streak),
        };
        conn.execute(
            "INSERT INTO session_state (session_id, mismatch_class, mismatch_streak, updated_at) \
             VALUES (?1, ?2, ?3, ?4) ON CONFLICT(session_id) DO UPDATE SET \
             mismatch_class = excluded.mismatch_class, mismatch_streak = excluded.mismatch_streak, \
             updated_at = excluded.updated_at",
            params![session_id, new_class, streak, now_secs()],
        )?;
        Ok(if mismatch { streak } else { 0 })
    }
}

fn row_to_stop(r: &Row) -> rusqlite::Result<StopRecord> {
    Ok(StopRecord {
        session_id: r.get(0)?,
        prompt_id: r.get(1)?,
        after_seq: r.get(2)?,
        decision: r.get(3)?,
        reason: r.get(4)?,
        unverified: r.get(5)?,
        declared: r.get(6)?,
        at: r.get(7)?,
    })
}

fn row_to_episode(r: &Row) -> rusqlite::Result<Episode> {
    Ok(Episode {
        id: r.get(0)?,
        seq: r.get(1)?,
        session_id: r.get(2)?,
        prompt_id: r.get(3)?,
        tool: r.get(4)?,
        summary: r.get(5)?,
        kind: r.get(6)?,
        verify_class: r.get(7)?,
        outcome: r.get(8)?,
        exit_code: r.get(9)?,
        duration_ms: r.get::<_, Option<i64>>(10)?.map(|d| d as u64),
        prediction: r.get(11)?,
        verdict: r.get(12)?,
        verdict_detail: r.get(13)?,
        ended_at: r.get(14)?,
        tree_fp: r.get(15)?,
        tree_root: r.get(16)?,
        tree_base: r.get(17)?,
    })
}

/// Adds a column to a table created by an older noesisd.
#[cfg(test)]
mod tests {
    use super::*;

    fn ep(id: &str, prompt: &str, kind: &str) -> NewEpisode {
        NewEpisode {
            id: id.into(),
            session_id: "s1".into(),
            prompt_id: Some(prompt.into()),
            cwd: None,
            tool: "Bash".into(),
            summary: "cargo test".into(),
            kind: kind.into(),
            verify_class: None,
            outcome: "ok".into(),
            exit_code: None,
            output_tail: String::new(),
            duration_ms: Some(5),
            prediction: None,
            verdict: None,
            verdict_detail: None,
            tree_fp: None,
            tree_root: None,
            tree_base: None,
            transcript_path: None,
            host: None,
        }
    }

    #[test]
    fn databases_from_before_tree_fp_are_migrated() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state.db");
        let old = SCHEMA.replace(
            ",\n    tree_fp        TEXT,\n    tree_root      TEXT,\n    tree_base      TEXT",
            "",
        );
        assert_ne!(old, SCHEMA);
        Connection::open(&db).unwrap().execute_batch(&old).unwrap();
        let s = EpisodeStore::open(&db).unwrap();
        let mut e = ep("t1", "p1", "edit");
        e.tree_fp = Some("f1".into());
        s.insert(&e).unwrap();
        assert_eq!(
            s.turn("s1", Some("p1")).unwrap()[0].tree_fp.as_deref(),
            Some("f1")
        );
        drop(s);
        EpisodeStore::open(&db).expect("reopening is idempotent");
    }

    fn open() -> (tempfile::TempDir, EpisodeStore) {
        let dir = tempfile::tempdir().unwrap();
        let s = EpisodeStore::open(&dir.path().join("state.db")).unwrap();
        (dir, s)
    }

    #[test]
    fn stops_record_where_in_the_turn_they_came() {
        let (_d, s) = open();
        let stop = |prompt: &str| StopRecord {
            session_id: "s1".into(),
            prompt_id: Some(prompt.into()),
            after_seq: -1,
            decision: "block".into(),
            reason: "unverified-edits".into(),
            unverified: true,
            declared: Some(false),
            at: 0,
        };
        s.insert_stop(&stop("p1")).unwrap();
        s.insert(&ep("t1", "p1", "edit")).unwrap();
        s.insert(&ep("t2", "p2", "edit")).unwrap();
        s.insert(&ep("t3", "p1", "verify")).unwrap();
        s.insert_stop(&stop("p1")).unwrap();
        let got = s.stops_since(0).unwrap();
        assert_eq!(
            got.iter().map(|r| r.after_seq).collect::<Vec<_>>(),
            [0, 3],
            "after_seq is the turn's last episode, ignoring other turns"
        );
        assert_eq!(got[1].declared, Some(false));
        assert!(got[1].at > 0);
        assert!(s.stops_since(i64::MAX).unwrap().is_empty());
    }

    #[test]
    fn turns_are_scoped_by_prompt_and_ordered() {
        let (_d, s) = open();
        assert!(s.insert(&ep("t1", "p1", "edit")).unwrap());
        assert!(s.insert(&ep("t2", "p2", "edit")).unwrap());
        assert!(s.insert(&ep("t3", "p1", "verify")).unwrap());
        assert!(!s.insert(&ep("t1", "p1", "other")).unwrap(), "duplicate id");
        let turn: Vec<_> = s
            .turn("s1", Some("p1"))
            .unwrap()
            .into_iter()
            .map(|e| (e.id, e.kind))
            .collect();
        assert_eq!(
            turn,
            [("t1".into(), "edit".into()), ("t3".into(), "verify".into())]
        );
        assert_eq!(s.recent(None, 2).unwrap()[0].id, "t3");
        assert!(s.recent(Some("other"), 10).unwrap().is_empty());
    }

    #[test]
    fn mismatch_streak_counts_per_class_and_resets_on_match() {
        let (_d, s) = open();
        assert_eq!(s.record_verdict("s1", "cargo test", true).unwrap(), 1);
        assert_eq!(s.record_verdict("s1", "cargo test", true).unwrap(), 2);
        assert_eq!(s.record_verdict("s1", "pytest", false).unwrap(), 0);
        assert_eq!(s.record_verdict("s1", "cargo test", true).unwrap(), 3);
        assert_eq!(s.record_verdict("s1", "cargo test", false).unwrap(), 0);
        assert_eq!(s.record_verdict("s1", "cargo test", true).unwrap(), 1);
        assert_eq!(s.record_verdict("s1", "pytest", true).unwrap(), 1);
    }
}
