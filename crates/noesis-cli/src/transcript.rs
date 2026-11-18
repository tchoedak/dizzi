//! Finds the newest Claude Code transcript for a working directory.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;

/// Claude Code stores transcripts under `<config>/projects/<slug(cwd)>/*.jsonl`.
pub fn project_slug(cwd: &Path) -> String {
    cwd.display()
        .to_string()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

pub fn claude_config_dir() -> Result<PathBuf> {
    match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()) {
        Some(d) => Ok(PathBuf::from(d)),
        None => Ok(noesis_contracts::paths::user_home()?.join(".claude")),
    }
}

pub fn latest_for_dir(cwd: &Path) -> Result<Option<PathBuf>> {
    let dir = claude_config_dir()?
        .join("projects")
        .join(project_slug(cwd));
    if !dir.exists() {
        return Ok(None);
    }
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let modified = entry.metadata()?.modified()?;
        if best.as_ref().map_or(true, |(t, _)| modified > *t) {
            best = Some((modified, path));
        }
    }
    Ok(best.map(|(_, p)| p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_matches_claude_code_layout() {
        assert_eq!(
            project_slug(Path::new("/Users/me/projects")),
            "-Users-me-projects"
        );
        assert_eq!(project_slug(Path::new("/a/b.c_d")), "-a-b-c-d");
    }
}
