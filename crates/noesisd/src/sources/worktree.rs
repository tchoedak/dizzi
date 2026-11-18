//! WorkingTreeSource: the fingerprint of a repo's changed source files, for
//! the evidence gate (rules in `noesis_episodes::tree`).
//!
//! Read-only: `git status` runs with `GIT_OPTIONAL_LOCKS=0`, so it never
//! takes `index.lock` from under the user's own git commands, and file
//! contents are read, never written.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use noesis_episodes::tree::{counts, parse_porcelain, Fingerprint};

/// Files larger than this are fingerprinted by size and mtime, not content.
const CONTENT_LIMIT_BYTES: u64 = 8 * 1024 * 1024;

fn git(dir: &Path, args: &[&str]) -> Result<std::process::Output> {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .with_context(|| format!("run git {}", args.join(" ")))
}

/// The repo root containing `cwd`, or `None` if it is not in a git repo.
fn repo_root(cwd: &Path) -> Result<Option<PathBuf>> {
    let out = git(cwd, &["rev-parse", "--show-toplevel"])?;
    if !out.status.success() {
        return Ok(None);
    }
    let root = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok((!root.is_empty()).then(|| PathBuf::from(root)))
}

/// Fingerprint of the changed source files under `cwd`'s repo, or `None`
/// outside a git repo. Two calls give the same value iff the same files
/// have the same contents (prose and untracked build output excluded).
pub fn fingerprint(cwd: &Path) -> Result<Option<String>> {
    if !cwd.is_dir() {
        return Ok(None);
    }
    let Some(root) = repo_root(cwd)? else {
        return Ok(None);
    };
    let out = git(
        &root,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )?;
    if !out.status.success() {
        bail!(
            "git status in {} failed: {}",
            root.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let mut changes: Vec<_> = parse_porcelain(&out.stdout)
        .into_iter()
        .filter(counts)
        .collect();
    changes.sort_by(|a, b| a.path.cmp(&b.path));
    let mut fp = Fingerprint::default();
    for c in &changes {
        fp.field(c.path.as_bytes());
        let path = root.join(&c.path);
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => fp.field(b"deleted"),
            Err(e) => return Err(e).with_context(|| format!("stat {}", path.display())),
            Ok(m) if m.is_dir() => fp.field(b"dir"),
            Ok(m) if m.is_file() && m.len() <= CONTENT_LIMIT_BYTES => {
                let bytes = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
                fp.field(&bytes);
            }
            Ok(m) => {
                let mtime = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_nanos());
                fp.field(format!("{}:{mtime}", m.len()).as_bytes());
            }
        }
    }
    Ok(Some(fp.hex()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, cmd: &str) {
        let ok = Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap()
            .success();
        assert!(ok, "{cmd}");
    }

    #[test]
    fn fingerprint_tracks_source_changes_only() {
        let d = tempfile::tempdir().unwrap();
        let fp = || fingerprint(d.path()).unwrap().unwrap();
        assert_eq!(fingerprint(d.path()).unwrap(), None, "not a repo");
        sh(
            d.path(),
            "git init -q && printf 'a\\n' > calc.py && git add . && \
             git -c user.email=t@t -c user.name=t commit -qm init",
        );
        let clean = fp();
        sh(
            d.path(),
            "mkdir -p __pycache__ && echo x > __pycache__/c.pyc && echo n > NOTES.md",
        );
        assert_eq!(fp(), clean, "artifacts and prose do not count");
        sh(d.path(), "printf 'b\\n' > calc.py");
        let edited = fp();
        assert_ne!(edited, clean);
        assert_eq!(fp(), edited, "stable without changes");
        sh(d.path(), "printf 'c\\n' > calc.py");
        assert_ne!(
            fp(),
            edited,
            "a second edit to a modified file still changes it"
        );
        sh(d.path(), "echo t > test_new.py");
        let added = fp();
        sh(d.path(), "rm calc.py");
        assert_ne!(fp(), added);
        assert!(!d.path().join(".git/index.lock").exists());
        // A subdirectory resolves to the same repo.
        sh(d.path(), "mkdir -p sub");
        assert_eq!(fingerprint(&d.path().join("sub")).unwrap(), Some(fp()));
    }
}
