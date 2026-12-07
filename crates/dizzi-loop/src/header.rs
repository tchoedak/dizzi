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
                    Ok(parse_status(&String::from_utf8_lossy(&o.stdout)))
                } else {
                    Err(one_line(&String::from_utf8_lossy(&o.stderr), 80))
                }
            });
        Body { git, sandbox }
    }
}

/// `git status --porcelain=v1 -b` output.
pub fn parse_status(out: &str) -> Git {
    let mut g = Git::default();
    for line in out.lines() {
        if let Some(b) = line.strip_prefix("## ") {
            g.branch = b.to_string();
        } else if line.starts_with("??") {
            g.untracked += 1;
        } else if !line.is_empty() {
            g.changed += 1;
        }
    }
    g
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
        Ok(g) => format!(
            "git: {} · {} changed, {} untracked",
            g.branch, g.changed, g.untracked
        ),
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
    cap(lines.join("\n"), MAX_CHARS)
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
                untracked: 1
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
    }
}
