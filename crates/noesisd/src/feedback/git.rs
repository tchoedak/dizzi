//! GitWorktreeAdapter: sole writer to the Noesis repo for fixer runs.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{bail, Context, Result};

pub struct GitWorktreeAdapter {
    repo: PathBuf,
}

impl GitWorktreeAdapter {
    pub fn new(repo: PathBuf) -> Self {
        Self { repo }
    }

    pub fn repo(&self) -> &Path {
        &self.repo
    }

    pub fn has_remote(&self, name: &str) -> Result<bool> {
        let out = git(&self.repo, &["remote"])?;
        Ok(out.lines().any(|l| l.trim() == name))
    }

    pub fn fetch(&self, remote: &str, branch: &str) -> Result<()> {
        git(&self.repo, &["fetch", "--quiet", remote, branch]).map(|_| ())
    }

    pub fn add_worktree(&self, path: &Path, branch: &str, base_ref: &str) -> Result<()> {
        if path.exists() {
            bail!("worktree path {} already exists", path.display());
        }
        let p = path.to_str().context("worktree path is not UTF-8")?;
        git(
            &self.repo,
            &["worktree", "add", "--quiet", "-b", branch, p, base_ref],
        )
        .map(|_| ())
    }

    pub fn commits_ahead(&self, wt: &Path, base_ref: &str) -> Result<u32> {
        let out = git(wt, &["rev-list", "--count", &format!("{base_ref}..HEAD")])?;
        out.trim()
            .parse()
            .with_context(|| format!("unexpected rev-list output {out:?}"))
    }

    pub fn diff(&self, wt: &Path, base_ref: &str) -> Result<String> {
        git(wt, &["diff", &format!("{base_ref}...HEAD")])
    }

    pub fn changed_files(&self, wt: &Path, base_ref: &str) -> Result<Vec<String>> {
        let out = git(wt, &["diff", "--name-only", &format!("{base_ref}...HEAD")])?;
        Ok(out.lines().map(str::to_string).collect())
    }

    pub fn commit_messages(&self, wt: &Path, base_ref: &str) -> Result<String> {
        git(wt, &["log", "--format=%B", &format!("{base_ref}..HEAD")])
    }

    /// Uncommitted or untracked paths (ignored files excluded).
    pub fn dirty_paths(&self, wt: &Path) -> Result<Vec<String>> {
        let out = git(wt, &["status", "--porcelain"])?;
        Ok(out.lines().map(|l| l.to_string()).collect())
    }

    /// Whether `needle` occurs verbatim anywhere in the tree at `base_ref`.
    pub fn text_in_tree(&self, wt: &Path, base_ref: &str, needle: &str) -> Result<bool> {
        let out = run(wt, &["grep", "-F", "-q", "-e", needle, base_ref, "--"])?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => bail!(
                "git grep failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        }
    }

    pub fn push(&self, wt: &Path, remote: &str, branch: &str) -> Result<()> {
        git(wt, &["push", "--quiet", "-u", remote, branch]).map(|_| ())
    }

    /// Opens a draft PR with `gh`; returns its URL.
    pub fn create_draft_pr(
        &self,
        wt: &Path,
        base: &str,
        branch: &str,
        title: &str,
        body: &str,
    ) -> Result<String> {
        let out = Command::new("gh")
            .args([
                "pr", "create", "--draft", "--base", base, "--head", branch, "--title", title,
                "--body", body,
            ])
            .current_dir(wt)
            .output()
            .context("spawn gh")?;
        if !out.status.success() {
            bail!(
                "gh pr create failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        stdout
            .lines()
            .rev()
            .find(|l| l.starts_with("http"))
            .map(str::to_string)
            .context("gh pr create printed no URL")
    }
}

fn run(cwd: &Path, args: &[&str]) -> Result<Output> {
    Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .with_context(|| format!("spawn git {}", args.join(" ")))
}

fn git(cwd: &Path, args: &[&str]) -> Result<String> {
    let out = run(cwd, args)?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}
