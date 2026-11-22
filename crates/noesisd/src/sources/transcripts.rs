//! TranscriptLocatorSource: finds a session's transcript by its id, for
//! episodes recorded before episodes carried their transcript path. Claude
//! Code names transcripts `<config dir>/projects/<slug>/<session id>.jsonl`
//! and Codex names rollouts `<codex home>/sessions/Y/M/D/rollout-*-<id>.jsonl`,
//! under any profile (`~/.claude`, `~/.claude-work`, `~/.codex-x`, ...).

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// The last `max_bytes` of a transcript; a line cut at the start fails to
/// parse and is skipped by the readers.
pub fn read_tail(path: &Path, max_bytes: u64) -> Result<String> {
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let len = f.metadata()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(max_bytes)))?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// The transcript of `session_id` under `home`, if one exists. Unreadable
/// directories are errors; a missing profile is not.
pub fn find(home: &Path, session_id: &str) -> Result<Option<PathBuf>> {
    if session_id.is_empty() || session_id.contains(['/', '\0']) {
        return Ok(None);
    }
    for profile in dirs(home)? {
        let name = profile
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name.starts_with(".claude") {
            for project in dirs(&profile.join("projects"))? {
                let p = project.join(format!("{session_id}.jsonl"));
                if p.is_file() {
                    return Ok(Some(p));
                }
            }
        } else if name.starts_with(".codex") {
            let suffix = format!("-{session_id}.jsonl");
            for y in dirs(&profile.join("sessions"))? {
                for m in dirs(&y)? {
                    for d in dirs(&m)? {
                        for f in
                            fs::read_dir(&d).with_context(|| format!("list {}", d.display()))?
                        {
                            let p = f?.path();
                            if p.file_name()
                                .is_some_and(|n| n.to_string_lossy().ends_with(&suffix))
                            {
                                return Ok(Some(p));
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(None)
}

/// Subdirectories of `dir`; none when `dir` does not exist.
fn dirs(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e).with_context(|| format!("list {}", dir.display())),
    };
    let mut out = Vec::new();
    for e in entries {
        let p = e?.path();
        if p.is_dir() {
            out.push(p);
        }
    }
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_claude_and_codex_transcripts_by_session_id() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let claude = h.join(".claude-work/projects/-Users-x-repo");
        fs::create_dir_all(&claude).unwrap();
        fs::write(claude.join("abc-123.jsonl"), "").unwrap();
        let codex = h.join(".codex/sessions/2026/11/19");
        fs::create_dir_all(&codex).unwrap();
        fs::write(codex.join("rollout-2026-11-19T09-59-29-def-456.jsonl"), "").unwrap();
        fs::create_dir_all(h.join(".config")).unwrap();

        assert_eq!(
            find(h, "abc-123").unwrap(),
            Some(claude.join("abc-123.jsonl"))
        );
        assert_eq!(
            find(h, "def-456").unwrap(),
            Some(codex.join("rollout-2026-11-19T09-59-29-def-456.jsonl"))
        );
        assert_eq!(find(h, "nope").unwrap(), None);
        assert_eq!(find(h, "../x").unwrap(), None);
        assert_eq!(find(h, "").unwrap(), None);
    }
}
