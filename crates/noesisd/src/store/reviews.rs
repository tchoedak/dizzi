//! ReviewStore: sole owner of the `reviews` table (build item 5,
//! review.md section 3). One row per claimed turn; the unique key is the
//! claim, so a turn is reviewed at most once however many stops it has.

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use noesis_contracts::Finding;
use noesis_review::report::ReviewRow;
use noesis_review::Woken;
use rusqlite::{params, Connection, Row};

use crate::util::now_secs;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS reviews (
    id             TEXT PRIMARY KEY,
    session_id     TEXT NOT NULL,
    prompt_id      TEXT NOT NULL,
    repo           TEXT,
    arm            TEXT NOT NULL,
    status         TEXT NOT NULL,
    reviewer       TEXT NOT NULL,
    files          TEXT NOT NULL,
    base           TEXT,
    started_at     INTEGER NOT NULL,
    ended_at       INTEGER,
    findings       TEXT,
    invalid        INTEGER NOT NULL DEFAULT 0,
    woke           INTEGER NOT NULL DEFAULT 0,
    fix_prompt_id  TEXT,
    error          TEXT,
    UNIQUE(session_id, prompt_id)
);
CREATE INDEX IF NOT EXISTS reviews_started ON reviews(started_at);
CREATE INDEX IF NOT EXISTS reviews_session ON reviews(session_id);
";

/// A turn being claimed for review.
#[derive(Debug, Clone)]
pub struct Claim<'a> {
    pub id: &'a str,
    pub session_id: &'a str,
    pub prompt_id: &'a str,
    pub repo: Option<&'a str>,
    pub arm: &'a str,
    pub status: &'a str,
    pub reviewer: &'a str,
    pub files: &'a [String],
    pub base: Option<&'a str>,
}

/// How a claimed review ended.
#[derive(Debug, Clone, Default)]
pub struct Finish<'a> {
    pub status: &'a str,
    pub findings: Option<&'a [Finding]>,
    pub invalid: u64,
    pub woke: bool,
    pub error: Option<&'a str>,
}

/// A stored review, with its turn key.
#[derive(Debug, Clone)]
pub struct Stored {
    pub id: String,
    pub prompt_id: String,
    pub row: ReviewRow,
}

pub struct ReviewStore {
    conn: Mutex<Connection>,
}

impl ReviewStore {
    pub fn open(db: &std::path::Path) -> Result<Self> {
        let conn = Connection::open(db).with_context(|| format!("open {}", db.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA).context("migrate reviews")?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| anyhow!("review store lock poisoned"))
    }

    pub fn generate_id() -> String {
        let hex = uuid::Uuid::new_v4().simple().to_string();
        format!("r-{}", &hex[..8])
    }

    /// Claims a turn. `false` when it was claimed before.
    pub fn claim(&self, c: &Claim) -> Result<bool> {
        let conn = self.lock()?;
        let n = conn
            .execute(
                "INSERT OR IGNORE INTO reviews (id, session_id, prompt_id, repo, arm, status, \
                 reviewer, files, base, started_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    c.id,
                    c.session_id,
                    c.prompt_id,
                    c.repo,
                    c.arm,
                    c.status,
                    c.reviewer,
                    serde_json::to_string(c.files)?,
                    c.base,
                    now_secs()
                ],
            )
            .with_context(|| format!("claim review of {} {}", c.session_id, c.prompt_id))?;
        Ok(n == 1)
    }

    pub fn finish(&self, id: &str, f: &Finish) -> Result<()> {
        let conn = self.lock()?;
        let findings = f.findings.map(serde_json::to_string).transpose()?;
        conn.execute(
            "UPDATE reviews SET status = ?2, findings = ?3, invalid = ?4, woke = ?5, error = ?6, \
             ended_at = ?7 WHERE id = ?1",
            params![
                id,
                f.status,
                findings,
                f.invalid as i64,
                f.woke,
                f.error,
                now_secs()
            ],
        )
        .with_context(|| format!("finish review {id}"))?;
        Ok(())
    }

    /// Reviews started since `since` (both arms and skipped ones).
    pub fn count_started_since(&self, since: i64) -> Result<u32> {
        let conn = self.lock()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM reviews WHERE started_at >= ?1 AND status != 'skipped-limit'",
            params![since],
            |r| r.get(0),
        )?;
        Ok(n.max(0) as u32)
    }

    /// Whether a turn has been claimed for review.
    pub fn claimed(&self, session_id: &str, prompt_id: &str) -> Result<bool> {
        let conn = self.lock()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM reviews WHERE session_id = ?1 AND prompt_id = ?2",
            params![session_id, prompt_id],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    /// Reviews in a session that woke it.
    pub fn woken(&self, session_id: &str) -> Result<Vec<Woken>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, COALESCE(ended_at, started_at), fix_prompt_id FROM reviews \
             WHERE session_id = ?1 AND woke = 1",
        )?;
        let rows = stmt.query_map(params![session_id], |r| {
            Ok(Woken {
                id: r.get(0)?,
                ended_at: r.get(1)?,
                fix_prompt_id: r.get(2)?,
            })
        })?;
        rows.collect::<rusqlite::Result<_>>()
            .context("read woken reviews")
    }

    pub fn link_fix(&self, review_id: &str, fix_prompt_id: &str) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE reviews SET fix_prompt_id = ?2 WHERE id = ?1 AND fix_prompt_id IS NULL",
            params![review_id, fix_prompt_id],
        )
        .with_context(|| format!("link fix turn of {review_id}"))?;
        Ok(())
    }

    /// Reviews left running by a noesisd that stopped. Returns how many.
    pub fn mark_interrupted(&self) -> Result<usize> {
        let conn = self.lock()?;
        let n = conn
            .execute(
                "UPDATE reviews SET status = 'interrupted', ended_at = ?1, \
                 error = 'noesisd stopped during the review' WHERE status = 'running'",
                params![now_secs()],
            )
            .context("mark interrupted reviews")?;
        Ok(n)
    }

    pub fn since(&self, since: i64) -> Result<Vec<Stored>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, prompt_id, session_id, arm, status, files, started_at, ended_at, \
             findings, invalid, woke, fix_prompt_id FROM reviews WHERE started_at >= ?1 \
             ORDER BY started_at, id",
        )?;
        let rows = stmt.query_map(params![since], row_to_stored)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.context("read reviews")??);
        }
        Ok(out)
    }

    pub fn get(&self, id: &str) -> Result<Option<Stored>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, prompt_id, session_id, arm, status, files, started_at, ended_at, \
             findings, invalid, woke, fix_prompt_id FROM reviews WHERE id = ?1",
        )?;
        let mut rows = stmt.query_map(params![id], row_to_stored)?;
        match rows.next() {
            Some(r) => Ok(Some(r.context("read review")??)),
            None => Ok(None),
        }
    }
}

/// A row whose JSON does not parse is an error, not an empty list.
fn row_to_stored(r: &Row) -> rusqlite::Result<Result<Stored>> {
    let id: String = r.get(0)?;
    let files: String = r.get(5)?;
    let findings: Option<String> = r.get(8)?;
    let parsed = (|| -> Result<(Vec<String>, Vec<Finding>)> {
        let files = serde_json::from_str(&files).with_context(|| format!("files of {id}"))?;
        let findings = match &findings {
            Some(f) => serde_json::from_str(f).with_context(|| format!("findings of {id}"))?,
            None => Vec::new(),
        };
        Ok((files, findings))
    })();
    let (files, findings) = match parsed {
        Ok(v) => v,
        Err(e) => return Ok(Err(e)),
    };
    Ok(Ok(Stored {
        id: id.clone(),
        prompt_id: r.get(1)?,
        row: ReviewRow {
            session_id: r.get(2)?,
            arm: r.get(3)?,
            status: r.get(4)?,
            files,
            started_at: r.get(6)?,
            ended_at: r.get(7)?,
            findings,
            invalid: r.get::<_, i64>(9)?.max(0) as u64,
            woke: r.get(10)?,
            fix_prompt_id: r.get(11)?,
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claim<'a>(id: &'a str, prompt: &'a str, files: &'a [String]) -> Claim<'a> {
        Claim {
            id,
            session_id: "s",
            prompt_id: prompt,
            repo: Some("/r"),
            arm: "reviewed",
            status: "running",
            reviewer: "codex",
            files,
            base: Some("abc"),
        }
    }

    #[test]
    fn a_turn_is_claimed_once_and_finishes_with_its_findings() {
        let dir = tempfile::tempdir().unwrap();
        let s = ReviewStore::open(&dir.path().join("state.db")).unwrap();
        let files = vec!["/r/a.rs".to_string()];
        assert!(s.claim(&claim("r1", "p1", &files)).unwrap());
        assert!(!s.claim(&claim("r2", "p1", &files)).unwrap());
        assert_eq!(s.count_started_since(0).unwrap(), 1);
        let f = [Finding {
            severity: "P1".into(),
            file: "a.rs".into(),
            line: Some(3),
            summary: "s".into(),
            failure_scenario: "f".into(),
        }];
        s.finish(
            "r1",
            &Finish {
                status: "done",
                findings: Some(&f),
                invalid: 2,
                woke: true,
                error: None,
            },
        )
        .unwrap();
        let w = s.woken("s").unwrap();
        assert_eq!((w.len(), w[0].fix_prompt_id.clone()), (1, None));
        s.link_fix("r1", "fix").unwrap();
        s.link_fix("r1", "other").unwrap();
        let got = s.get("r1").unwrap().unwrap();
        assert_eq!(got.row.fix_prompt_id.as_deref(), Some("fix"));
        assert_eq!((got.row.findings.len(), got.row.invalid), (1, 2));
        assert_eq!(got.row.files, files);
        assert!(got.row.ended_at.is_some());
    }

    #[test]
    fn running_reviews_are_interrupted_at_startup() {
        let dir = tempfile::tempdir().unwrap();
        let s = ReviewStore::open(&dir.path().join("state.db")).unwrap();
        s.claim(&claim("r1", "p1", &[])).unwrap();
        assert_eq!(s.mark_interrupted().unwrap(), 1);
        assert_eq!(s.since(0).unwrap()[0].row.status, "interrupted");
        assert_eq!(s.mark_interrupted().unwrap(), 0);
    }
}
