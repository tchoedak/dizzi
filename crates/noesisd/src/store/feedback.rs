//! FeedbackStore: sole owner of the `feedback_notes` table and of the
//! per-note directories under `~/.noesis/feedback/<id>/`.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{anyhow, Context, Result};
use noesis_contracts::{
    FeedbackAnchor, FeedbackNote, FeedbackSource, FeedbackStatus, NewFeedback, StatusUpdate,
};
use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::util::{now_secs, private_dir};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS feedback_notes (
    id               TEXT PRIMARY KEY,
    comment          TEXT NOT NULL,
    anchor_json      TEXT NOT NULL,
    cwd              TEXT,
    source           TEXT NOT NULL,
    status           TEXT NOT NULL,
    reply            TEXT,
    branch           TEXT,
    pr_url           TEXT,
    anchored_entries INTEGER NOT NULL,
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS feedback_notes_status ON feedback_notes(status);
";

const COLUMNS: &str = "id, comment, anchor_json, cwd, source, status, reply, branch, pr_url, \
                       anchored_entries, created_at, updated_at";

pub struct FeedbackStore {
    conn: Mutex<Connection>,
    notes_dir: PathBuf,
}

impl FeedbackStore {
    pub fn open(home: &Path) -> Result<Self> {
        let db = home.join("state.db");
        let conn = Connection::open(&db).with_context(|| format!("open {}", db.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA)
            .context("migrate feedback_notes")?;
        Ok(Self {
            conn: Mutex::new(conn),
            notes_dir: home.join("feedback"),
        })
    }

    pub fn generate_id() -> String {
        let hex = uuid::Uuid::new_v4().simple().to_string();
        format!("fb-{}", &hex[..6])
    }

    /// Private per-note directory: transcript snapshot, brief, fixer log.
    pub fn note_dir(&self, id: &str) -> Result<PathBuf> {
        let dir = self.notes_dir.join(id);
        private_dir(&dir).with_context(|| format!("create {}", dir.display()))?;
        Ok(dir)
    }

    pub fn insert(
        &self,
        id: &str,
        new: &NewFeedback,
        anchored_entries: u32,
    ) -> Result<FeedbackNote> {
        let now = now_secs();
        let anchor_json = serde_json::to_string(&new.anchor)?;
        {
            let conn = self.lock()?;
            conn.execute(
                "INSERT INTO feedback_notes (id, comment, anchor_json, cwd, source, status, \
                 anchored_entries, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
                params![
                    id,
                    new.comment,
                    anchor_json,
                    new.cwd,
                    new.source.as_str(),
                    FeedbackStatus::New.as_str(),
                    anchored_entries,
                    now
                ],
            )
            .with_context(|| format!("insert feedback note {id}"))?;
        }
        self.get(id)?
            .ok_or_else(|| anyhow!("note {id} vanished right after insert"))
    }

    pub fn get(&self, id: &str) -> Result<Option<FeedbackNote>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM feedback_notes WHERE id = ?1"
        ))?;
        let row = stmt.query_row(params![id], raw_row).optional()?;
        row.map(decode).transpose()
    }

    pub fn list(&self, include_closed: bool) -> Result<Vec<FeedbackNote>> {
        let notes = self.query_all(&format!(
            "SELECT {COLUMNS} FROM feedback_notes ORDER BY created_at, id"
        ))?;
        Ok(notes
            .into_iter()
            .filter(|n| include_closed || !n.status.is_terminal())
            .collect())
    }

    pub fn with_status(&self, status: FeedbackStatus) -> Result<Vec<FeedbackNote>> {
        Ok(self
            .list(true)?
            .into_iter()
            .filter(|n| n.status == status)
            .collect())
    }

    /// Sets status; `reply`/`branch` overwrite only when provided.
    pub fn update(&self, u: &StatusUpdate, pr_url: Option<&str>) -> Result<FeedbackNote> {
        let changed = {
            let conn = self.lock()?;
            conn.execute(
                "UPDATE feedback_notes SET status = ?2, reply = COALESCE(?3, reply), \
                 branch = COALESCE(?4, branch), pr_url = COALESCE(?5, pr_url), updated_at = ?6 \
                 WHERE id = ?1",
                params![
                    u.id,
                    u.status.as_str(),
                    u.reply,
                    u.branch,
                    pr_url,
                    now_secs()
                ],
            )?
        };
        if changed == 0 {
            return Err(anyhow!("no feedback note with id {}", u.id));
        }
        self.get(&u.id)?
            .ok_or_else(|| anyhow!("note {} vanished during update", u.id))
    }

    fn query_all(&self, sql: &str) -> Result<Vec<FeedbackNote>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], raw_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(decode(r?)?);
        }
        Ok(out)
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| anyhow!("feedback store mutex poisoned"))
    }
}

type RawRow = (
    String,
    String,
    String,
    Option<String>,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    u32,
    i64,
    i64,
);

fn raw_row(r: &Row<'_>) -> rusqlite::Result<RawRow> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
        r.get(8)?,
        r.get(9)?,
        r.get(10)?,
        r.get(11)?,
    ))
}

fn decode(r: RawRow) -> Result<FeedbackNote> {
    let (id, comment, anchor_json, cwd, source, status, reply, branch, pr_url, n, created, updated) =
        r;
    let anchor: FeedbackAnchor = serde_json::from_str(&anchor_json)
        .with_context(|| format!("note {id}: bad anchor_json"))?;
    let status = FeedbackStatus::parse(&status)
        .ok_or_else(|| anyhow!("note {id}: unknown status {status:?}"))?;
    let source = match source.as_str() {
        "hook" => FeedbackSource::Hook,
        "cli" => FeedbackSource::Cli,
        other => return Err(anyhow!("note {id}: unknown source {other:?}")),
    };
    Ok(FeedbackNote {
        id,
        comment,
        anchor,
        cwd,
        source,
        status,
        reply,
        branch,
        pr_url,
        anchored_entries: n,
        created_at: created,
        updated_at: updated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_note(comment: &str) -> NewFeedback {
        NewFeedback {
            comment: comment.into(),
            anchor: FeedbackAnchor::Unanchored,
            cwd: Some("/w".into()),
            source: FeedbackSource::Cli,
        }
    }

    #[test]
    fn insert_get_update_list() {
        let home = tempfile::tempdir().unwrap();
        let store = FeedbackStore::open(home.path()).unwrap();
        let id = FeedbackStore::generate_id();
        let n = store.insert(&id, &new_note("too chatty"), 3).unwrap();
        assert_eq!(n.status, FeedbackStatus::New);
        assert_eq!(n.anchored_entries, 3);

        let u = store
            .update(
                &StatusUpdate {
                    id: id.clone(),
                    status: FeedbackStatus::Working,
                    reply: None,
                    branch: Some("feedback/x".into()),
                },
                None,
            )
            .unwrap();
        assert_eq!(u.branch.as_deref(), Some("feedback/x"));

        let done = store
            .update(
                &StatusUpdate {
                    id: id.clone(),
                    status: FeedbackStatus::Resolved,
                    reply: Some("fixed".into()),
                    branch: None,
                },
                Some("https://pr"),
            )
            .unwrap();
        assert_eq!(done.branch.as_deref(), Some("feedback/x"), "branch kept");
        assert_eq!(done.pr_url.as_deref(), Some("https://pr"));
        assert!(store.list(false).unwrap().is_empty());
        assert_eq!(store.list(true).unwrap().len(), 1);
    }

    #[test]
    fn updating_a_missing_note_is_an_error() {
        let home = tempfile::tempdir().unwrap();
        let store = FeedbackStore::open(home.path()).unwrap();
        let err = store
            .update(
                &StatusUpdate {
                    id: "fb-nope".into(),
                    status: FeedbackStatus::Resolved,
                    reply: None,
                    branch: None,
                },
                None,
            )
            .unwrap_err();
        assert!(err.to_string().contains("fb-nope"));
    }
}
