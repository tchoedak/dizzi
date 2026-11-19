//! WorkingTreeSource: the fingerprint of a repo's source files that differ
//! from a base commit, for the evidence gate (rules in
//! `noesis_episodes::tree`).
//!
//! Read-only: git runs with `GIT_OPTIONAL_LOCKS=0`, so it never takes
//! `index.lock` from under the user's own git commands, and file contents
//! are read, never written.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use noesis_episodes::tree::{counts, nul_paths, Change, Fingerprint};

/// Files larger than this are fingerprinted by size and mtime, not content.
const CONTENT_LIMIT_BYTES: u64 = 8 * 1024 * 1024;
/// Git's empty tree: the base of a repo with no commits yet.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

fn git(dir: &Path, args: &[&str]) -> Result<std::process::Output> {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .with_context(|| format!("run git {}", args.join(" ")))
}

fn git_ok(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = git(dir, args)?;
    if !out.status.success() {
        bail!(
            "git {} in {} failed: {}",
            args.join(" "),
            dir.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

/// The repo root containing `cwd`, or `None` if it is not in a git repo.
pub fn repo_root(cwd: &Path) -> Result<Option<PathBuf>> {
    if !cwd.is_dir() {
        return Ok(None);
    }
    let out = git(cwd, &["rev-parse", "--show-toplevel"])?;
    if !out.status.success() {
        return Ok(None);
    }
    let root = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok((!root.is_empty()).then(|| PathBuf::from(root)))
}

/// The `origin` remote URL, or `None` when the repo has no `origin`.
pub fn origin_url(root: &Path) -> Result<Option<String>> {
    let out = git(root, &["config", "--get", "remote.origin.url"])?;
    let url = String::from_utf8_lossy(&out.stdout).trim().to_string();
    // `git config --get` exits 1 when the key is unset; anything else failed.
    match out.status.code() {
        Some(0) => Ok((!url.is_empty()).then_some(url)),
        Some(1) => Ok(None),
        _ => bail!(
            "git config in {} failed: {}",
            root.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

/// Tracked and untracked (not ignored) files, repo-relative.
pub fn files(root: &Path) -> Result<Vec<String>> {
    let out = git_ok(
        root,
        &[
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ],
    )?;
    Ok(nul_paths(&out))
}

/// The commit checked out now, or the empty tree in a repo with no commits.
pub fn head(root: &Path) -> Result<String> {
    let out = git(root, &["rev-parse", "--verify", "-q", "HEAD"])?;
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok(if out.status.success() && !id.is_empty() {
        id
    } else {
        EMPTY_TREE.to_string()
    })
}

/// Fingerprint of the source files in `root` whose working-tree contents
/// differ from `base` (tracked changes, committed or not, plus untracked
/// files). Two calls with the same base give the same value iff the same
/// files have the same contents; prose and untracked build output are
/// excluded.
pub fn fingerprint(root: &Path, base: &str) -> Result<String> {
    let tracked = git_ok(root, &["diff", "--name-only", "-z", "--no-renames", base])?;
    let untracked = git_ok(root, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    let mut changes: Vec<Change> = nul_paths(&tracked)
        .into_iter()
        .map(|path| Change {
            path,
            untracked: false,
        })
        .chain(nul_paths(&untracked).into_iter().map(|path| Change {
            path,
            untracked: true,
        }))
        .filter(counts)
        .collect();
    changes.sort_by(|a, b| a.path.cmp(&b.path));
    changes.dedup_by(|a, b| a.path == b.path);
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
    Ok(fp.hex())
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
    fn fingerprint_tracks_source_changes_against_the_base() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(repo_root(d.path()).unwrap(), None, "not a repo");
        sh(d.path(), "git init -q");
        let root = repo_root(d.path()).unwrap().unwrap();
        assert_eq!(head(&root).unwrap(), EMPTY_TREE, "no commits yet");
        sh(
            d.path(),
            "printf 'a\\n' > calc.py && git add . && \
             git -c user.email=t@t -c user.name=t commit -qm init",
        );
        let base = head(&root).unwrap();
        let fp = || fingerprint(&root, &base).unwrap();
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
        // Committing changes no content: same fingerprint against the base.
        sh(
            d.path(),
            "git add -A && git -c user.email=t@t -c user.name=t commit -qm fix",
        );
        assert_eq!(fp(), edited, "a commit is not an edit");
        sh(d.path(), "printf 'c\\n' > calc.py");
        assert_ne!(fp(), edited, "an edit after the commit is");
        sh(d.path(), "git checkout -q calc.py");
        assert_eq!(
            fp(),
            edited,
            "restoring the committed file restores the fingerprint"
        );
        sh(d.path(), "echo t > test_new.py");
        let added = fp();
        assert_ne!(added, edited);
        sh(d.path(), "rm calc.py");
        assert_ne!(fp(), added, "a deletion is a change");
        assert!(!d.path().join(".git/index.lock").exists());
        sh(d.path(), "mkdir -p sub && touch sub/x.rs");
        assert_eq!(repo_root(&d.path().join("sub")).unwrap(), Some(root));
    }
}
