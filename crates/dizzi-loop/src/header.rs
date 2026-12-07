//! WorkspaceHeader (inspiration 1.1, 1.4, 12.3): a compact, hard-capped
//! view of the session's state, rendered fresh before every model request
//! from what the loop observed, never accumulated. The ledger and the
//! renderer are pure; `Body::gather` is the one effect (it asks git).
//!
//! The loop sends it as a turn-scoped system message
//! (`clear_at: "next_user_message"`), so each request shows only the newest
//! copy and earlier copies, kept in place for an append-only history, cost
//! no input tokens.

use std::path::Path;
use std::process::Command;

use dizzi_episodes::evidence::{is_code_edit, verification_class};
use dizzi_episodes::observe::{verification_outcome, Outcome};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The header's hard cap in characters (1.4): items are cut to fit, never
/// allowed to grow it.
pub const MAX_CHARS: usize = 1500;
const GOAL_CHARS: usize = 300;
const SESSION_GOAL_CHARS: usize = 160;
const CHECK_CHARS: usize = 80;
const FILES_SHOWN: usize = 8;
const BRANCH_CHARS: usize = 60;
const BRANCH_FILE_CHARS: usize = 60;
const METRICS_SHOWN: usize = 3;
const METRIC_NAME_CHARS: usize = 24;
const METRIC_VALUE_CHARS: usize = 40;
const BACKGROUND_PIDS_SHOWN: usize = 8;

/// How the last check ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckResult {
    Passed,
    Failed(Option<i32>),
    /// Its exit status was not its own (a pipe, `; echo`) and its output
    /// said neither.
    Unclear,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub command: String,
    pub result: CheckResult,
    /// The ledger step it ran at.
    pub step: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Metric {
    pub name: String,
    pub value: String,
}

/// What the loop has seen this session. Each header entry in the transcript
/// carries it, so a resumed session renders the header it would have.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    /// The session's first human prompt.
    pub session_goal: Option<String>,
    /// The current turn's human prompt.
    pub goal: Option<String>,
    /// The current turn continues from a second model's review.
    pub reviewing: bool,
    pub turn: u32,
    /// Model requests this session.
    pub step: u32,
    /// Files changed through the file tools, workspace-relative, in order.
    pub edited: Vec<String>,
    /// Step of the last code edit.
    pub last_edit: Option<u32>,
    pub last_check: Option<Check>,
    /// Input tokens of the last request: the size of the context.
    pub context_tokens: u64,
    /// Most recent branch observed by the loop, persisted in header entries.
    #[serde(default)]
    pub git_branch: Option<String>,
    /// Branch before the most recent branch change observed this session.
    #[serde(default)]
    pub previous_git_branch: Option<String>,
    /// Latest metric claims made by the model, newest first.
    #[serde(default)]
    pub metrics: Vec<Metric>,
    /// Processes reported by a bash call and their most recent liveness.
    #[serde(default)]
    pub background: Vec<BackgroundJob>,
    /// A liveness check error, shown rather than treated as an exited process.
    #[serde(default)]
    pub background_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundJob {
    pub pid: u32,
    pub command: String,
    #[serde(default = "yes")]
    pub alive: bool,
    #[serde(default = "yes")]
    pub known: bool,
    #[serde(default)]
    pub reported: bool,
}

fn yes() -> bool {
    true
}

impl Ledger {
    /// Record `metric: <name> <value>` lines in a final assistant message.
    /// A value of `-` clears that name. Fenced examples are ignored.
    pub fn record_metrics(&mut self, text: &str) {
        let mut fence: Option<char> = None;
        for line in text.lines() {
            let trimmed = line.trim_start();
            if let Some(mark) = trimmed.chars().next().filter(|c| *c == '`' || *c == '~') {
                let count = trimmed.chars().take_while(|c| *c == mark).count();
                if count >= 3 {
                    if fence == Some(mark) {
                        fence = None;
                    } else if fence.is_none() {
                        fence = Some(mark);
                    }
                    continue;
                }
            }
            if fence.is_some() || !line.starts_with("metric: ") {
                continue;
            }
            let Some((name, value)) = line[8..].trim().split_once(char::is_whitespace) else {
                continue;
            };
            if name.is_empty()
                || name.chars().count() > METRIC_NAME_CHARS
                || !name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                continue;
            }
            let value = value.trim();
            if value.is_empty() {
                continue;
            }
            self.metrics.retain(|metric| metric.name != name);
            if value != "-" {
                self.metrics.insert(
                    0,
                    Metric {
                        name: name.to_string(),
                        value: one_line(value, METRIC_VALUE_CHARS),
                    },
                );
                self.metrics.truncate(METRICS_SHOWN);
            }
        }
    }

    pub fn human_turn(&mut self, prompt: &str) {
        self.turn += 1;
        self.session_goal.get_or_insert_with(|| prompt.to_string());
        self.goal = Some(prompt.to_string());
        self.reviewing = false;
    }

    /// A review's wake: the goal stays the human's.
    pub fn review_turn(&mut self) {
        self.turn += 1;
        self.reviewing = true;
    }

    pub fn request(&mut self) {
        self.step += 1;
    }

    pub fn context(&mut self, tokens: u64) {
        self.context_tokens = tokens;
    }

    /// Keep branch transitions visible across requests and transcript resume.
    pub fn observe_git(&mut self, git: &Result<Git, String>) {
        let Ok(git) = git else { return };
        let branch = branch_name(&git.branch);
        // Mid-rebase or detached: not a branch the work moved to, so a
        // finished rebase does not read as a rename from `HEAD`.
        if branch.starts_with("HEAD") {
            return;
        }
        if let Some(previous) = &self.git_branch {
            if previous != branch {
                self.previous_git_branch = Some(previous.clone());
            }
        }
        self.git_branch = Some(branch.to_string());
    }

    pub fn background_started(&mut self, processes: &[crate::tools::BackgroundProcess]) {
        self.background
            .extend(processes.iter().map(|p| BackgroundJob {
                pid: p.pid,
                command: p.command.clone(),
                alive: true,
                known: true,
                reported: false,
            }));
    }

    /// Apply the process checker's result and retain newly exited jobs for
    /// exactly one rendered header.
    pub fn refresh_background(
        &mut self,
        result: Result<Vec<(u32, crate::tools::ProcessState)>, String>,
    ) {
        self.background.retain(|job| job.alive || !job.reported);
        self.background_error = None;
        match result {
            Ok(statuses) => {
                for job in self.background.iter_mut().filter(|job| job.alive) {
                    match statuses
                        .iter()
                        .find(|(pid, _)| *pid == job.pid)
                        .map(|(_, state)| state)
                    {
                        Some(crate::tools::ProcessState::Alive) => job.known = true,
                        Some(crate::tools::ProcessState::Exited) => {
                            job.alive = false;
                            job.known = true;
                        }
                        Some(crate::tools::ProcessState::Unknown) | None => {
                            job.known = false;
                            self.background_error =
                                Some(format!("could not check pid {}", job.pid));
                        }
                    }
                }
            }
            Err(e) => {
                self.background_error = Some(e);
                for job in self.background.iter_mut().filter(|job| job.alive) {
                    job.known = false;
                }
            }
        }
    }

    pub fn background_rendered(&mut self) {
        for job in self
            .background
            .iter_mut()
            .filter(|job| job.known && !job.alive)
        {
            job.reported = true;
        }
    }

    /// One tool call, in Claude Code's name and input shape, as the loop
    /// reports it to dizzid.
    pub fn call(
        &mut self,
        host_tool: &str,
        host_input: &Value,
        failed: bool,
        exit_code: Option<i32>,
        output: &str,
    ) {
        if host_tool == "Bash" {
            let command = host_input["command"].as_str().unwrap_or_default();
            let Some(class) = verification_class(command) else {
                return;
            };
            if class.starts_with("run ") {
                return;
            }
            let reported = if failed { Outcome::Fail } else { Outcome::Ok };
            let result = match verification_outcome(command, reported, output) {
                Outcome::Ok => CheckResult::Passed,
                Outcome::Fail if reported == Outcome::Fail => CheckResult::Failed(exit_code),
                Outcome::Fail => CheckResult::Failed(None),
                Outcome::Interrupted | Outcome::Unknown => CheckResult::Unclear,
            };
            self.last_check = Some(Check {
                command: one_line(command, CHECK_CHARS),
                result,
                step: self.step,
            });
            return;
        }
        if failed {
            return;
        }
        let Some(path) = host_input["file_path"].as_str() else {
            return;
        };
        if is_code_edit(host_tool, host_input) {
            self.last_edit = Some(self.step);
        }
        if matches!(host_tool, "Write" | "Edit") && !self.edited.iter().any(|p| p == path) {
            self.edited.push(path.to_string());
        }
    }

    /// Whether code changed after the last passing check (the evidence
    /// gate's question, answered from what this loop saw).
    pub fn verified(&self) -> Option<bool> {
        let edit = self.last_edit?;
        Some(
            matches!(&self.last_check, Some(c) if c.result == CheckResult::Passed && c.step >= edit),
        )
    }
}

/// The body state (12.3) read at render time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Body {
    /// `git status -b` facts, or why they are missing.
    pub git: Result<Git, String>,
    pub sandbox: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Git {
    pub branch: String,
    pub changed: usize,
    pub untracked: usize,
    pub operation: Option<String>,
    /// The first tracked change's file name (untracked files excluded).
    pub first_changed: Option<String>,
    /// Some tracked change is in the index / in the working tree.
    pub staged: bool,
    pub unstaged: bool,
    /// Modified or added source paths, relative to the workspace.
    pub changed_sources: Vec<String>,
}

impl Body {
    /// Asks git in the workspace. A failure is shown in the header, not
    /// hidden.
    pub fn gather(root: &Path, sandbox: bool) -> Body {
        let git = Command::new("git")
            .args(["status", "--porcelain=v1", "-b"])
            .current_dir(root)
            .output()
            .map_err(|e| format!("git failed to start: {e}"))
            .and_then(|o| {
                if o.status.success() {
                    let mut git = parse_status(&String::from_utf8_lossy(&o.stdout));
                    git.operation = operation_state(root);
                    Ok(git)
                } else {
                    Err(one_line(&String::from_utf8_lossy(&o.stderr), 80))
                }
            });
        Body { git, sandbox }
    }
}

/// The in-progress operation, if any. Unreadable metadata is shown on the
/// git line; it does not hide the branch and counts git status gave.
fn operation_state(root: &Path) -> Option<String> {
    git_directory(root)
        .and_then(|dir| git_operation(&dir))
        .unwrap_or_else(|e| Some(format!("operation state unknown: {e}")))
}

/// Resolve the repository metadata directory without starting another git process.
fn git_directory(root: &Path) -> Result<std::path::PathBuf, String> {
    let dot_git = root.join(".git");
    match std::fs::metadata(&dot_git) {
        Ok(metadata) if metadata.is_dir() => Ok(dot_git),
        Ok(_) => {
            let contents = std::fs::read_to_string(&dot_git)
                .map_err(|e| format!("could not read .git: {e}"))?;
            let target = contents
                .trim()
                .strip_prefix("gitdir: ")
                .ok_or_else(|| "invalid .git file".to_string())?;
            let path = Path::new(target);
            Ok(if path.is_absolute() {
                path.to_path_buf()
            } else {
                root.join(path)
            })
        }
        Err(e) => Err(format!("could not inspect .git: {e}")),
    }
}

/// Git operation markers are in the per-worktree git dir, including for linked worktrees.
fn git_operation(git_dir: &Path) -> Result<Option<String>, String> {
    let entries = std::fs::read_dir(git_dir).map_err(|e| format!("could not read git dir: {e}"))?;
    let mut rebasing = false;
    let mut merging = false;
    let mut cherry_picking = false;
    for entry in entries {
        let entry = entry.map_err(|e| format!("could not read git dir entry: {e}"))?;
        match entry.file_name().to_str() {
            Some("rebase-merge" | "rebase-apply") => rebasing = true,
            Some("MERGE_HEAD") => merging = true,
            Some("CHERRY_PICK_HEAD") => cherry_picking = true,
            _ => {}
        }
    }
    Ok(if rebasing {
        Some("rebasing".into())
    } else if merging {
        Some("merging".into())
    } else if cherry_picking {
        Some("cherry-picking".into())
    } else {
        None
    })
}

/// Drop tracking and ahead/behind text from `git status -b` before comparing names.
fn branch_name(status: &str) -> &str {
    status.split_once("...").map_or(status, |(name, _)| name)
}

/// `git status --porcelain=v1 -b` output.
pub fn parse_status(out: &str) -> Git {
    let mut g = Git::default();
    for line in out.lines() {
        if let Some(b) = line.strip_prefix("## ") {
            g.branch = b.to_string();
        } else if line.starts_with("??") {
            g.untracked += 1;
            let path = status_path(&line[3..]);
            record_changed(&mut g, "??", path);
        } else if !line.is_empty() {
            g.changed += 1;
            if line.len() >= 3 {
                let path = status_path(&line[3..]);
                record_changed(&mut g, &line[..2], path);
            }
        }
    }
    g
}

fn record_changed(g: &mut Git, xy: &str, path: String) {
    if xy != "??" {
        if g.first_changed.is_none() {
            let name = Path::new(&path)
                .file_name()
                .unwrap_or_else(|| std::ffi::OsStr::new(&path))
                .to_string_lossy()
                .into_owned();
            g.first_changed = Some(one_line(&name, BRANCH_FILE_CHARS));
        }
        let mut xy = xy.chars();
        g.staged |= xy.next().is_some_and(|x| x != ' ');
        g.unstaged |= xy.next().is_some_and(|y| y != ' ');
    }
    if !xy.contains('D') && is_source_path(&path) {
        g.changed_sources.push(path);
    }
}

fn is_source_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| {
            matches!(
                ext,
                "rs" | "c"
                    | "h"
                    | "cc"
                    | "cpp"
                    | "cxx"
                    | "m"
                    | "mm"
                    | "py"
                    | "js"
                    | "jsx"
                    | "ts"
                    | "tsx"
                    | "go"
                    | "java"
                    | "kt"
                    | "swift"
                    | "dart"
                    | "lua"
                    | "ex"
                    | "exs"
                    | "hs"
                    | "clj"
                    | "cljs"
                    | "vue"
                    | "svelte"
                    | "rb"
                    | "php"
                    | "cs"
                    | "scala"
                    | "sh"
            )
        })
}

fn status_path(raw: &str) -> String {
    if let Some((_, new)) = split_rename(raw) {
        return if new.starts_with('"') {
            unquote_git_path(new)
        } else {
            new.to_string()
        };
    }
    if raw.starts_with('"') {
        unquote_git_path(raw)
    } else {
        raw.to_string()
    }
}

fn split_rename(path: &str) -> Option<(&str, &str)> {
    let mut quoted = false;
    let mut escaped = false;
    let bytes = path.as_bytes();
    let mut i = 0;
    while i + 4 <= bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
        } else if quoted && b == b'\\' {
            escaped = true;
        } else if b == b'"' {
            quoted = !quoted;
        } else if !quoted && &bytes[i..i + 4] == b" -> " {
            return Some((&path[..i], &path[i + 4..]));
        }
        i += 1;
    }
    None
}

fn unquote_git_path(raw: &str) -> String {
    let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return raw.to_string();
    };
    let mut out = Vec::new();
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        i += 1;
        if i >= bytes.len() {
            out.push(b'\\');
            break;
        }
        match bytes[i] {
            b't' => {
                out.push(b'\t');
                i += 1;
            }
            b'n' => {
                out.push(b'\n');
                i += 1;
            }
            b'r' => {
                out.push(b'\r');
                i += 1;
            }
            b'\\' | b'"' => {
                out.push(bytes[i]);
                i += 1;
            }
            b'0'..=b'7' if i + 2 < bytes.len() => {
                let digit = |b: u8| (b - b'0') as u16;
                let value = digit(bytes[i]) * 64 + digit(bytes[i + 1]) * 8 + digit(bytes[i + 2]);
                out.push(value as u8);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The header text, at most `MAX_CHARS`.
pub fn render(l: &Ledger, body: &Body) -> String {
    let mut lines = vec![
        "dizzi workspace header: the session's state now, rendered fresh for this request."
            .to_string(),
    ];
    if let Some(g) = &l.goal {
        lines.push(format!("goal: {}", one_line(g, GOAL_CHARS)));
    }
    if !l.metrics.is_empty() {
        lines.push(format!(
            "numbers: {}",
            l.metrics
                .iter()
                .take(METRICS_SHOWN)
                .map(|m| format!("{} {}", m.name, m.value))
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    if l.turn > 1 {
        if let Some(s) = l
            .session_goal
            .as_ref()
            .filter(|s| Some(*s) != l.goal.as_ref())
        {
            lines.push(format!(
                "session began with: {}",
                one_line(s, SESSION_GOAL_CHARS)
            ));
        }
    }
    if l.reviewing {
        lines.push("now: answering a second model's review of your last turn".into());
    }
    lines.push(format!(
        "turn {} · request {} · context {} tokens",
        l.turn,
        l.step,
        tokens(l.context_tokens)
    ));
    if !l.edited.is_empty() {
        let shown: Vec<&str> = l
            .edited
            .iter()
            .rev()
            .take(FILES_SHOWN)
            .map(String::as_str)
            .collect();
        let more = l.edited.len().saturating_sub(FILES_SHOWN);
        lines.push(format!(
            "edited this session (newest first): {}{}",
            shown.join(", "),
            if more > 0 {
                format!(" (+{more} more)")
            } else {
                String::new()
            }
        ));
    }
    match &l.last_check {
        Some(c) => {
            let ago = match l.step.saturating_sub(c.step) {
                0 => "this request".to_string(),
                1 => "1 request ago".to_string(),
                n => format!("{n} requests ago"),
            };
            let how = match c.result {
                CheckResult::Passed => "passed".to_string(),
                CheckResult::Failed(Some(code)) => format!("failed (exit {code})"),
                CheckResult::Failed(None) => "failed".to_string(),
                CheckResult::Unclear => {
                    "unclear (its exit status was not its own and its output said neither)"
                        .to_string()
                }
            };
            lines.push(format!("last check: `{}` {how}, {ago}", c.command));
        }
        None => lines.push("last check: none yet".into()),
    }
    match l.verified() {
        Some(true) => {
            lines.push("evidence: the last code edit is covered by a passing check".into())
        }
        Some(false) => lines.push("evidence: code changed since the last passing check".into()),
        None => {}
    }
    lines.push(match &body.git {
        Ok(g) => {
            let was = l
                .previous_git_branch
                .as_ref()
                .filter(|previous| {
                    l.git_branch.as_deref() == Some(branch_name(&g.branch))
                        && previous.as_str() != branch_name(&g.branch)
                })
                .map(|previous| format!(" (was {})", one_line(previous, BRANCH_CHARS)))
                .unwrap_or_default();
            let operation = g
                .operation
                .as_ref()
                .map(|operation| format!(" ({operation})"))
                .unwrap_or_default();
            let detail = match &g.first_changed {
                Some(name) => {
                    let more = match g.changed.saturating_sub(1) {
                        0 => String::new(),
                        n => format!(" +{n}"),
                    };
                    let state = match (g.staged, g.unstaged) {
                        (true, false) => "staged",
                        (false, true) => "unstaged",
                        _ => "mixed",
                    };
                    format!(" ({name}{more}, {state})")
                }
                None => String::new(),
            };
            format!(
                "git: {}{was}{operation} · {} changed{detail}, {} untracked",
                g.branch, g.changed, g.untracked
            )
        }
        Err(e) => format!("git: unavailable ({e})"),
    });
    lines.push(format!(
        "sandbox: {}",
        if body.sandbox { "on" } else { "OFF" }
    ));
    if !l.background.is_empty() {
        let alive: Vec<String> = l
            .background
            .iter()
            .filter(|job| job.known && job.alive)
            .take(BACKGROUND_PIDS_SHOWN)
            .map(|job| job.pid.to_string())
            .collect();
        let alive_count = l
            .background
            .iter()
            .filter(|job| job.known && job.alive)
            .count();
        let exited = l
            .background
            .iter()
            .filter(|job| job.known && !job.alive)
            .count();
        let unknown = l.background.iter().filter(|job| !job.known).count();
        lines.push(format!(
            "background: {} alive{}{}",
            alive_count,
            if alive.is_empty() {
                String::new()
            } else {
                format!(
                    " (pids {}{})",
                    alive.join(", "),
                    if alive_count > BACKGROUND_PIDS_SHOWN {
                        format!(", +{} more", alive_count - BACKGROUND_PIDS_SHOWN)
                    } else {
                        String::new()
                    }
                )
            },
            if exited > 0 {
                format!(", {exited} exited")
            } else {
                String::new()
            } + &if unknown > 0 {
                format!(", {unknown} unknown")
            } else {
                String::new()
            } + &l
                .background_error
                .as_ref()
                .map(|e| format!(" (check unavailable: {})", one_line(e, 80)))
                .unwrap_or_default()
        ));
    } else if let Some(e) = &l.background_error {
        lines.push(format!("background: unavailable ({})", one_line(e, 120)));
    }
    fit(&mut lines, MAX_CHARS);
    cap(lines.join("\n"), MAX_CHARS)
}

/// Lines that can give up characters when the header is over its cap, in
/// the order they give: prose the model already has in the conversation,
/// before the state lines (check, evidence, git, sandbox, background) that
/// it has nowhere else.
const ELASTIC: [&str; 4] = [
    "edited this session",
    "session began with:",
    "goal:",
    "numbers:",
];
/// What an elastic line keeps at least, so it still says what it is.
const ELASTIC_MIN: usize = 60;

fn fit(lines: &mut [String], max: usize) {
    let total = |ls: &[String]| {
        ls.iter().map(|l| l.chars().count()).sum::<usize>() + ls.len().saturating_sub(1)
    };
    for prefix in ELASTIC {
        let over = total(lines).saturating_sub(max);
        if over == 0 {
            return;
        }
        if let Some(line) = lines.iter_mut().find(|l| l.starts_with(prefix)) {
            let n = line.chars().count();
            let keep = n.saturating_sub(over + 1).max(ELASTIC_MIN.min(n));
            if keep < n {
                *line = line.chars().take(keep).collect::<String>() + "…";
            }
        }
    }
}

fn tokens(n: u64) -> String {
    if n >= 1000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

/// The first line of `s`, at most `max` characters, marked when cut.
fn one_line(s: &str, max: usize) -> String {
    let line = s.trim().lines().next().unwrap_or_default();
    let more = line.chars().count() > max || s.trim().lines().nth(1).is_some();
    let mut out: String = line.chars().take(max).collect();
    if more {
        out.push('…');
    }
    out
}

fn cap(s: String, max: usize) -> String {
    if s.chars().count() <= max {
        return s;
    }
    let mut out: String = s.chars().take(max - 1).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn body() -> Body {
        Body {
            git: Ok(Git {
                branch: "main...origin/main".into(),
                changed: 2,
                untracked: 1,
                ..Git::default()
            }),
            sandbox: true,
        }
    }

    fn bash(l: &mut Ledger, command: &str, failed: bool, code: Option<i32>, output: &str) {
        l.call("Bash", &json!({"command": command}), failed, code, output);
    }

    fn edit(l: &mut Ledger, path: &str) {
        l.call(
            "Edit",
            &json!({"file_path": path, "old_string": "a", "new_string": "b"}),
            false,
            None,
            "",
        );
    }

    #[test]
    fn the_header_shows_the_goal_edits_the_last_check_and_the_body() {
        let mut l = Ledger::default();
        l.human_turn("fix the failing test in orders");
        l.request();
        l.context(23_400);
        edit(&mut l, "src/orders.rs");
        l.request();
        bash(
            &mut l,
            "cargo test -p orders",
            true,
            Some(101),
            "test result: FAILED. 1 passed; 1 failed",
        );
        l.request();
        let h = render(&l, &body());
        assert!(h.contains("goal: fix the failing test in orders"), "{h}");
        assert!(
            h.contains("turn 1 · request 3 · context 23.4k tokens"),
            "{h}"
        );
        assert!(
            h.contains("edited this session (newest first): src/orders.rs"),
            "{h}"
        );
        assert!(
            h.contains("last check: `cargo test -p orders` failed (exit 101), 1 request ago"),
            "{h}"
        );
        assert!(
            h.contains("evidence: code changed since the last passing check"),
            "{h}"
        );
        assert!(
            h.contains("git: main...origin/main · 2 changed, 1 untracked"),
            "{h}"
        );
        assert!(h.ends_with("sandbox: on"), "{h}");
        assert!(!h.contains("session began with"), "{h}");
    }

    #[test]
    fn git_header_names_the_first_changed_file_and_its_index_state() {
        let g =
            parse_status("## main\n?? notes.txt\n?? src/new.rs\n M src/focus.rs\nM  src/run.rs\n");
        assert_eq!(g.first_changed.as_deref(), Some("focus.rs"));
        assert!(g.staged && g.unstaged);
        // An untracked source file is newer code the binary may lack.
        assert_eq!(
            g.changed_sources,
            vec!["src/new.rs", "src/focus.rs", "src/run.rs"]
        );
        let h = render(
            &Ledger::default(),
            &Body {
                git: Ok(g),
                sandbox: false,
            },
        );
        assert!(
            h.contains("git: main · 2 changed (focus.rs +1, mixed), 2 untracked"),
            "{h}"
        );
    }

    #[test]
    fn only_untracked_files_add_no_changed_detail() {
        let g = parse_status("## main\n?? docs/mockups/\n?? tmp/\n");
        assert_eq!(g.first_changed, None);
        let h = render(
            &Ledger::default(),
            &Body {
                git: Ok(g),
                sandbox: false,
            },
        );
        assert!(h.contains("git: main · 0 changed, 2 untracked"), "{h}");
        let staged = parse_status("## main\nM  a.rs\nA  b.rs\n");
        assert!(staged.staged && !staged.unstaged);
    }

    #[test]
    fn git_status_paths_handle_quotes_and_renames() {
        let g =
            parse_status("## main\nR  \"old name.rs\" -> \"new name.rs\"\n M \"src/a\\tb.rs\"\n");
        assert_eq!(g.first_changed.as_deref(), Some("new name.rs"));
        assert!(g.staged && g.unstaged);
        assert_eq!(g.changed_sources, vec!["new name.rs", "src/a\tb.rs"]);
    }

    #[test]
    fn metrics_track_latest_values_clear_and_ignore_fenced_text() {
        let mut l = Ledger::default();
        l.record_metrics("`metric: bad 0`\n```text\nmetric: fenced 0\n```\nmetric: pass 27/124\nmetric: tokens 3.9M\n");
        l.record_metrics("metric: pass 73/124 (58.9%)\nmetric: tokens -\nmetric: pass 61/124");
        assert_eq!(
            l.metrics,
            vec![Metric {
                name: "pass".into(),
                value: "61/124".into()
            }]
        );
        let h = render(&l, &body());
        assert!(h.contains("numbers: pass 61/124"), "{h}");
        assert!(!h.contains("fenced"), "{h}");
    }

    #[test]
    fn metrics_are_bounded_and_absent_when_empty() {
        let mut l = Ledger::default();
        assert!(!render(&l, &body()).contains("numbers:"));
        for i in 0..8 {
            l.record_metrics(&format!("metric: m{i} {i}\n"));
        }
        let h = render(&l, &body());
        assert!(h.contains("numbers: m7 7; m6 6; m5 5"), "{h}");
        assert!(!h.contains("m4 4"), "{h}");
    }

    #[test]
    fn old_transcript_ledgers_deserialize_without_metrics() {
        let mut old = serde_json::to_value(Ledger::default()).unwrap();
        old.as_object_mut().unwrap().remove("metrics");
        let restored: Ledger = serde_json::from_value(old).unwrap();
        assert!(restored.metrics.is_empty());
    }

    #[test]
    fn a_passing_check_after_the_edit_covers_it_and_an_edit_after_it_does_not() {
        let mut l = Ledger::default();
        l.human_turn("go");
        l.request();
        edit(&mut l, "src/a.rs");
        l.request();
        bash(
            &mut l,
            "cargo test",
            false,
            Some(0),
            "test result: ok. 3 passed; 0 failed",
        );
        assert_eq!(l.verified(), Some(true));
        l.request();
        edit(&mut l, "src/b.rs");
        assert_eq!(l.verified(), Some(false));
        // Prose is not code: a docs edit leaves the evidence alone.
        let mut d = Ledger::default();
        d.request();
        edit(&mut d, "docs/notes.md");
        assert_eq!(d.verified(), None);
        assert_eq!(d.edited, vec!["docs/notes.md"]);
    }

    #[test]
    fn a_piped_check_is_judged_by_its_output_and_runs_are_not_checks() {
        let mut l = Ledger::default();
        l.request();
        bash(
            &mut l,
            "cargo test 2>&1 | tail -3",
            false,
            Some(0),
            "test result: FAILED. 0 passed; 2 failed",
        );
        assert_eq!(
            l.last_check.as_ref().unwrap().result,
            CheckResult::Failed(None)
        );
        bash(
            &mut l,
            "cargo test | tail -1",
            false,
            Some(0),
            "warning: unused",
        );
        assert_eq!(l.last_check.as_ref().unwrap().result, CheckResult::Unclear);
        bash(&mut l, "ls src", false, Some(0), "a.rs");
        bash(&mut l, "python3 scripts/x.py", false, Some(0), "");
        assert_eq!(
            l.last_check.as_ref().unwrap().command,
            "cargo test | tail -1"
        );
    }

    #[test]
    fn later_turns_keep_the_session_goal_and_a_review_keeps_the_human_goal() {
        let mut l = Ledger::default();
        l.human_turn("add a library with f");
        l.human_turn("now document it");
        l.review_turn();
        let h = render(&l, &body());
        assert!(h.contains("goal: now document it"), "{h}");
        assert!(
            h.contains("session began with: add a library with f"),
            "{h}"
        );
        assert!(h.contains("now: answering a second model's review"), "{h}");
        l.human_turn("next");
        assert!(!render(&l, &body()).contains("now: answering"));
    }

    #[test]
    fn a_review_wake_keeps_the_latest_human_goal() {
        let mut l = Ledger::default();
        l.human_turn("first task");
        l.human_turn("work on the benchmark results");
        l.review_turn();
        let h = render(&l, &body());
        assert!(h.contains("goal: work on the benchmark results"), "{h}");
        assert!(!h.contains("goal: answering a second model"), "{h}");
    }

    #[test]
    fn branch_change_is_shown_and_survives_ledger_serialization() {
        let mut l = Ledger::default();
        l.observe_git(&Ok(Git {
            branch: "bench-multi-model".into(),
            ..Git::default()
        }));
        l.observe_git(&Ok(Git {
            branch: "bench-billing".into(),
            ..Git::default()
        }));
        let restored: Ledger = serde_json::from_str(&serde_json::to_string(&l).unwrap()).unwrap();
        let b = Body {
            git: Ok(Git {
                branch: "bench-billing".into(),
                ..Git::default()
            }),
            sandbox: false,
        };
        assert!(render(&restored, &b).contains("git: bench-billing (was bench-multi-model)"));
        assert!(!render(&Ledger::default(), &b).contains("(was"));
    }

    #[test]
    fn branch_tracking_changes_do_not_look_like_branch_renames() {
        let mut l = Ledger::default();
        l.observe_git(&Ok(Git {
            branch: "main...origin/main [ahead 1]".into(),
            ..Git::default()
        }));
        l.observe_git(&Ok(Git {
            branch: "main...origin/main [ahead 2]".into(),
            ..Git::default()
        }));
        let body = Body {
            git: Ok(Git {
                branch: "main...origin/main [ahead 2]".into(),
                ..Git::default()
            }),
            sandbox: false,
        };
        assert!(!render(&l, &body).contains("(was"));
    }

    #[test]
    fn the_git_line_shows_branch_history_operation_and_change_detail_together() {
        let mut l = Ledger::default();
        for branch in ["bench-multi-model", "bench-billing"] {
            l.observe_git(&Ok(Git {
                branch: branch.into(),
                ..Git::default()
            }));
        }
        let mut g =
            parse_status("## bench-billing\n M src/focus.rs\n M src/run.rs\n M src/main.rs\n");
        g.operation = Some("rebasing".into());
        let h = render(
            &l,
            &Body {
                git: Ok(g),
                sandbox: true,
            },
        );
        assert!(
            h.contains("git: bench-billing (was bench-multi-model) (rebasing) · 3 changed (focus.rs +2, unstaged), 0 untracked"),
            "{h}"
        );
    }

    #[test]
    fn an_overfull_header_trims_prose_lines_and_keeps_the_state_lines() {
        let mut l = Ledger::default();
        l.human_turn(&"s".repeat(400));
        l.human_turn(&"g".repeat(400));
        for i in 0..3 {
            l.record_metrics(&format!(
                "metric: {}{i} {}\n",
                "n".repeat(22),
                "v".repeat(60)
            ));
        }
        for i in 0..20 {
            l.edited.push(format!(
                "crates/dizzi-loop/src/some/deeper/path/file_{i}.rs"
            ));
        }
        l.last_check = Some(Check {
            command: one_line(&"cargo test ".repeat(20), CHECK_CHARS),
            result: CheckResult::Unclear,
            step: 0,
        });
        l.last_edit = Some(1);
        l.reviewing = true;
        l.background = (0..12)
            .map(|i| BackgroundJob {
                pid: 4_000_000_000 + i,
                command: "x".into(),
                alive: i < 10,
                known: true,
                reported: false,
            })
            .collect();
        let branch = format!("{}...origin/{} [ahead 12]", "c".repeat(80), "c".repeat(80));
        let mut g = parse_status(&format!(
            "## {branch}\n M {}.rs\n M b.rs\n",
            "f".repeat(200)
        ));
        g.operation = Some("cherry-picking".into());
        let h = render(
            &l,
            &Body {
                git: Ok(g),
                sandbox: false,
            },
        );
        assert!(h.chars().count() <= MAX_CHARS, "{}", h.chars().count());
        for line in [
            "evidence:",
            "git: ccc",
            "(cherry-picking)",
            "sandbox: OFF",
            "background: 10 alive",
        ] {
            assert!(h.contains(line), "missing {line}:\n{h}");
        }
        assert!(h.contains("goal: ggg"), "{h}");
    }

    #[test]
    fn a_finished_rebase_does_not_read_as_a_rename_from_head() {
        let mut l = Ledger::default();
        for branch in ["feature", "HEAD (no branch)", "feature"] {
            l.observe_git(&Ok(Git {
                branch: branch.into(),
                ..Git::default()
            }));
        }
        let b = Body {
            git: Ok(Git {
                branch: "feature".into(),
                ..Git::default()
            }),
            sandbox: false,
        };
        assert!(!render(&l, &b).contains("(was"), "{}", render(&l, &b));
    }

    #[test]
    fn unreadable_git_metadata_is_shown_not_hidden() {
        let dir = tempfile::tempdir().unwrap();
        let op = operation_state(&dir.path().join("missing"));
        assert!(
            op.as_deref()
                .is_some_and(|o| o.starts_with("operation state unknown: could not inspect .git")),
            "{op:?}"
        );
        let b = Body {
            git: Ok(Git {
                branch: "trunk".into(),
                changed: 1,
                operation: op,
                ..Git::default()
            }),
            sandbox: true,
        };
        let h = render(&Ledger::default(), &b);
        assert!(h.contains("git: trunk (operation state unknown"), "{h}");
        assert!(h.contains("1 changed"), "{h}");
    }

    #[test]
    fn old_ledgers_load_without_git_branch_history() {
        let l: Ledger = serde_json::from_str(
            r#"{"session_goal":null,"goal":"keep working","reviewing":false,"turn":1,"step":0,"edited":[],"last_edit":null,"last_check":null,"context_tokens":0}"#,
        )
        .unwrap();
        assert_eq!(l.goal.as_deref(), Some("keep working"));
        assert!(l.git_branch.is_none());
        assert!(l.previous_git_branch.is_none());
    }

    #[test]
    fn git_operation_state_is_detected_from_git_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path().join(".git");
        std::fs::create_dir(&git_dir).unwrap();
        std::fs::create_dir(git_dir.join("rebase-merge")).unwrap();
        assert_eq!(
            git_operation(&git_dir).unwrap().as_deref(),
            Some("rebasing")
        );
        std::fs::remove_dir_all(git_dir.join("rebase-merge")).unwrap();
        std::fs::write(git_dir.join("MERGE_HEAD"), "").unwrap();
        assert_eq!(git_operation(&git_dir).unwrap().as_deref(), Some("merging"));
        std::fs::remove_file(git_dir.join("MERGE_HEAD")).unwrap();
        std::fs::write(git_dir.join("CHERRY_PICK_HEAD"), "").unwrap();
        assert_eq!(
            git_operation(&git_dir).unwrap().as_deref(),
            Some("cherry-picking")
        );
    }

    #[test]
    fn git_directory_follows_worktree_git_file() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("worktree");
        let metadata = dir.path().join("metadata");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::create_dir_all(&metadata).unwrap();
        std::fs::write(worktree.join(".git"), "gitdir: ../metadata\n").unwrap();
        assert_eq!(
            git_directory(&worktree).unwrap(),
            worktree.join("../metadata")
        );
    }

    #[test]
    fn the_header_is_hard_capped_and_long_items_are_cut() {
        let mut l = Ledger::default();
        l.human_turn(&"x".repeat(5000));
        for i in 0..200 {
            edit(&mut l, &format!("src/{}/{i}.rs", "d".repeat(40)));
        }
        let h = render(&l, &body());
        assert!(h.chars().count() <= MAX_CHARS, "{}", h.chars().count());
        assert!(
            h.contains(&format!("goal: {}…", "x".repeat(GOAL_CHARS))),
            "{h}"
        );
        assert!(h.contains("(+192 more)"), "{h}");
        let multi = one_line("first line\nsecond", 100);
        assert_eq!(multi, "first line…");
    }

    #[test]
    fn git_status_is_parsed_and_its_absence_is_shown() {
        let g =
            parse_status("## main...origin/main [ahead 1]\n M src/a.rs\nA  src/b.rs\n?? new.txt\n");
        assert_eq!(
            g,
            Git {
                branch: "main...origin/main [ahead 1]".into(),
                changed: 2,
                untracked: 1,
                operation: None,
                first_changed: Some("a.rs".into()),
                staged: true,
                unstaged: true,
                changed_sources: vec!["src/a.rs".into(), "src/b.rs".into()],
            }
        );
        let none = Body {
            git: Err("not a git repository".into()),
            sandbox: false,
        };
        let h = render(&Ledger::default(), &none);
        assert!(
            h.contains("git: unavailable (not a git repository)") && h.ends_with("sandbox: OFF"),
            "{h}"
        );
        assert!(h.contains("last check: none yet"), "{h}");
    }

    #[test]
    fn background_line_only_appears_for_known_jobs_and_counts_each_state() {
        let mut l = Ledger::default();
        assert!(!render(&l, &body()).contains("background:"));
        l.background = vec![
            BackgroundJob {
                pid: 1234,
                command: "sweep.sh".into(),
                alive: true,
                known: true,
                reported: false,
            },
            BackgroundJob {
                pid: 1240,
                command: "worker".into(),
                alive: true,
                known: true,
                reported: false,
            },
            BackgroundJob {
                pid: 1242,
                command: "old".into(),
                alive: false,
                known: true,
                reported: false,
            },
        ];
        assert!(render(&l, &body()).contains("background: 2 alive (pids 1234, 1240), 1 exited"));
        let encoded = serde_json::to_value(&l).unwrap();
        let mut old: Value = encoded;
        old.as_object_mut().unwrap().remove("background");
        old.as_object_mut().unwrap().remove("background_error");
        assert!(serde_json::from_value::<Ledger>(old).is_ok());
    }

    #[test]
    fn an_exited_process_is_reported_once_then_pruned() {
        let mut l = Ledger::default();
        l.background.push(BackgroundJob {
            pid: u32::MAX,
            command: "finished".into(),
            alive: false,
            known: true,
            reported: false,
        });
        assert!(render(&l, &body()).contains("background: 0 alive, 1 exited"));
        l.background_rendered();
        l.refresh_background(Ok(Vec::new()));
        assert!(!render(&l, &body()).contains("background:"));
    }

    #[test]
    fn a_live_pid_that_exits_is_shown_then_removed() {
        let mut l = Ledger::default();
        l.background.push(BackgroundJob {
            pid: 1234,
            command: "worker".into(),
            alive: true,
            known: true,
            reported: false,
        });
        l.refresh_background(Ok(vec![(1234, crate::tools::ProcessState::Exited)]));
        assert!(render(&l, &body()).contains("background: 0 alive, 1 exited"));
        l.background_rendered();
        l.refresh_background(Ok(Vec::new()));
        assert!(!render(&l, &body()).contains("background:"));
    }

    #[test]
    fn a_liveness_error_is_visible_without_calling_the_job_exited() {
        let mut l = Ledger::default();
        l.background.push(BackgroundJob {
            pid: 1234,
            command: "worker".into(),
            alive: true,
            known: true,
            reported: false,
        });
        l.refresh_background(Err("permission denied".into()));
        let h = render(&l, &body());
        assert!(
            h.contains("background: 0 alive, 1 unknown (check unavailable: permission denied)"),
            "{h}"
        );
        assert_eq!(h.matches("background:").count(), 1, "{h}");
    }

    #[test]
    fn gather_reads_a_real_repo_and_reports_a_non_repo() {
        let dir = tempfile::tempdir().unwrap();
        let b = Body::gather(dir.path(), true);
        assert!(b.git.is_err(), "{b:?}");
        let ok = Command::new("git")
            .args(["init", "-q", "-b", "trunk"])
            .current_dir(dir.path())
            .status()
            .unwrap()
            .success();
        assert!(ok);
        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        let g = Body::gather(dir.path(), true).git.unwrap();
        assert!(g.branch.contains("trunk") && g.untracked == 1, "{g:?}");
        std::fs::create_dir(dir.path().join(".git/rebase-apply")).unwrap();
        let g = Body::gather(dir.path(), true).git.unwrap();
        assert_eq!(g.operation.as_deref(), Some("rebasing"));
        let rendered = render(
            &Ledger::default(),
            &Body {
                git: Ok(g),
                sandbox: true,
            },
        );
        assert!(rendered.contains("(rebasing)"), "{rendered}");
    }
}
