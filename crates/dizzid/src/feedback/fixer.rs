//! FixerAgentAdapter: sole launcher of headless coding agents.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::config::FixerConfig;

#[derive(Debug)]
pub struct FixerRun {
    pub success: bool,
    pub exit: String,
    pub timed_out: bool,
    pub log_path: PathBuf,
}

pub struct FixerEnv<'a> {
    pub note_id: &'a str,
    pub brief_path: &'a Path,
    pub result_path: &'a Path,
    /// The main repo's `.git`: worktree commits write there, outside the worktree.
    pub git_dir: &'a Path,
}

pub fn build_command(
    cfg: &FixerConfig,
    worktree: &Path,
    prompt: &str,
    env: &FixerEnv<'_>,
) -> Result<Command> {
    let mut cmd = match cfg {
        FixerConfig::Codex { model } => {
            let mut c = Command::new("codex");
            c.arg("exec")
                .arg("-C")
                .arg(worktree)
                .args(["-s", "workspace-write"]);
            // Cargo needs its home writable for lock files; network stays off.
            let cargo_home = match std::env::var_os("CARGO_HOME") {
                Some(h) => PathBuf::from(h),
                None => dizzi_contracts::paths::user_home()?.join(".cargo"),
            };
            c.arg("-c").arg(format!(
                "sandbox_workspace_write.writable_roots=[{:?}, {:?}]",
                cargo_home.display().to_string(),
                env.git_dir.display().to_string()
            ));
            if let Some(m) = model {
                c.args(["-m", m]);
            }
            c.arg(prompt);
            c.env("CARGO_NET_OFFLINE", "true");
            c
        }
        FixerConfig::Claude { model } => {
            let mut c = Command::new("claude");
            c.args(["-p", "--permission-mode", "acceptEdits"]);
            if let Some(m) = model {
                c.args(["--model", m]);
            }
            c.arg(prompt);
            c
        }
        FixerConfig::Dizzi { model } => {
            // Worktree commits write the main repo's `.git`; network stays
            // on for the model, Cargo stays offline as with Codex.
            let mut c = dizzi_run(model, prompt)?;
            c.arg("--add-dir").arg(env.git_dir);
            c.env("CARGO_NET_OFFLINE", "true");
            c
        }
        FixerConfig::Auto => return Err(unresolved()),
        FixerConfig::Command { argv } => {
            let (prog, args) = argv.split_first().context("empty fixer argv")?;
            let mut c = Command::new(prog);
            c.args(args);
            c
        }
    };
    cmd.current_dir(worktree)
        .env("DIZZI_NOTE_ID", env.note_id)
        .env("DIZZI_BRIEF", env.brief_path)
        .env("DIZZI_RESULT", env.result_path)
        .stdin(Stdio::null());
    Ok(cmd)
}

/// Files a sleep run hands its agent (memory.md section 3).
pub struct SleepFiles<'a> {
    pub instructions: &'a Path,
    pub digest: &'a Path,
    pub schema: &'a Path,
    /// Where the agent's final answer lands.
    pub result: &'a Path,
}

/// Env var that turns dizzi's own hooks off in a session dizzi launched,
/// so a sleep run records no episodes and gets no memories.
pub const HOOKS_OFF_ENV: &str = "DIZZI_HOOKS";

/// A read-only, fresh-context agent run in `repo` for sleep. Codex and
/// Claude Code can read the repo and the run's files but change nothing.
/// Codex writes its answer to `files.result` itself; Claude Code prints it,
/// so its stdout must be sent there (`answer_on_stdout`).
pub fn build_sleep_command(
    cfg: &FixerConfig,
    repo: &Path,
    prompt: &str,
    files: &SleepFiles<'_>,
) -> Result<(Command, bool)> {
    let run_dir = files.digest.parent().unwrap_or(repo);
    let (mut cmd, answer_on_stdout) = read_only_command(
        cfg,
        repo,
        prompt,
        run_dir,
        files.schema,
        files.result,
        "Read,Grep,Glob",
    )?;
    cmd.env("DIZZI_SLEEP_INSTRUCTIONS", files.instructions)
        .env("DIZZI_SLEEP_DIGEST", files.digest)
        .env("DIZZI_SLEEP_SCHEMA", files.schema)
        .env("DIZZI_SLEEP_RESULT", files.result);
    Ok((cmd, answer_on_stdout))
}

/// The files of one review run.
pub struct ReviewFiles<'a> {
    pub instructions: &'a Path,
    pub schema: &'a Path,
    pub result: &'a Path,
}

/// Git commands a Claude Code reviewer may run: they only read.
const REVIEW_CLAUDE_TOOLS: &str =
    "Read,Grep,Glob,Bash(git diff:*),Bash(git show:*),Bash(git log:*),Bash(git status:*)";

/// A read-only, fresh-context run in `repo` that may also read git: the
/// reviewer (review.md section 2, env prefix `DIZZI_REVIEW`) and the
/// intention judge (intentions.md section 7, `DIZZI_JUDGE`). The command
/// adapter gets `<prefix>_INSTRUCTIONS`, `_SCHEMA` and `_RESULT`.
pub fn build_review_command(
    cfg: &FixerConfig,
    repo: &Path,
    prompt: &str,
    files: &ReviewFiles<'_>,
    env_prefix: &str,
) -> Result<(Command, bool)> {
    let run_dir = files.instructions.parent().unwrap_or(repo);
    let (mut cmd, answer_on_stdout) = read_only_command(
        cfg,
        repo,
        prompt,
        run_dir,
        files.schema,
        files.result,
        REVIEW_CLAUDE_TOOLS,
    )?;
    cmd.env(format!("{env_prefix}_INSTRUCTIONS"), files.instructions)
        .env(format!("{env_prefix}_SCHEMA"), files.schema)
        .env(format!("{env_prefix}_RESULT"), files.result);
    Ok((cmd, answer_on_stdout))
}

fn read_only_command(
    cfg: &FixerConfig,
    repo: &Path,
    prompt: &str,
    run_dir: &Path,
    schema: &Path,
    result: &Path,
    claude_tools: &str,
) -> Result<(Command, bool)> {
    let (mut cmd, answer_on_stdout) = match cfg {
        FixerConfig::Codex { model } => {
            let mut c = Command::new("codex");
            c.arg("exec")
                .arg("-C")
                .arg(repo)
                .args(["-s", "read-only", "--ephemeral"])
                .arg("--output-schema")
                .arg(schema)
                .arg("-o")
                .arg(result);
            if let Some(m) = model {
                c.args(["-m", m]);
            }
            c.arg(prompt);
            (c, false)
        }
        FixerConfig::Claude { model } => {
            let mut c = Command::new("claude");
            c.args([
                "-p",
                "--no-session-persistence",
                "--allowedTools",
                claude_tools,
                "--add-dir",
            ])
            .arg(run_dir);
            if let Some(m) = model {
                c.args(["--model", m]);
            }
            c.arg(prompt);
            (c, true)
        }
        FixerConfig::Dizzi { model } => {
            let mut c = dizzi_run(model, prompt)?;
            c.args(["--read-only", "--no-web", "--add-dir"])
                .arg(run_dir)
                .arg("--output")
                .arg(result);
            (c, false)
        }
        FixerConfig::Auto => return Err(unresolved()),
        FixerConfig::Command { argv } => {
            let (prog, args) = argv.split_first().context("empty agent argv")?;
            let mut c = Command::new(prog);
            c.args(args);
            (c, false)
        }
    };
    cmd.current_dir(repo)
        .env(HOOKS_OFF_ENV, "off")
        .stdin(Stdio::null());
    Ok((cmd, answer_on_stdout))
}

/// `dizzi run` for one prompt with the binary dizzid runs from: no dizzid
/// session (so no episodes, gate or review), no MCP, and nothing kept.
fn dizzi_run(model: &Option<String>, prompt: &str) -> Result<Command> {
    let exe = std::env::current_exe().context("the dizzi binary dizzid runs from")?;
    let mut c = Command::new(exe);
    // No failover: a session dizzid launches stays on the model it was
    // given, and its usage running out is a failed run (docs/failover.md).
    c.args([
        "run",
        "--no-daemon",
        "--no-mcp",
        "--no-failover",
        "--ephemeral",
        "--plain",
    ])
    // `=`: a prompt starting with `-` is not taken for a flag.
    .arg(format!("--prompt={prompt}"));
    // The bash sandbox is macOS's. Elsewhere a read-only run reads through
    // its git tool, and a fixer runs commands unconfined.
    if !cfg!(target_os = "macos") {
        c.arg("--no-sandbox");
    }
    if let Some(m) = model {
        c.args(["--model", m]);
    }
    Ok(c)
}

fn unresolved() -> anyhow::Error {
    anyhow::anyhow!(
        "agent kind \"auto\" reached a launch unresolved; dizzid resolves it when it starts"
    )
}

pub fn run_fixer(cmd: Command, log_path: &Path, timeout: Duration) -> Result<FixerRun> {
    let log = File::create(log_path).with_context(|| format!("create {}", log_path.display()))?;
    run_agent(cmd, log.try_clone()?, log, log_path, timeout)
}

/// Runs an agent with its stdout and stderr sent to the given files,
/// killing it at `timeout`.
pub fn run_agent(
    mut cmd: Command,
    stdout: File,
    stderr: File,
    log_path: &Path,
    timeout: Duration,
) -> Result<FixerRun> {
    cmd.stdout(stdout).stderr(stderr);
    let mut child = cmd.spawn().context("spawn agent")?;
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(FixerRun {
                success: status.success(),
                exit: status.to_string(),
                timed_out: false,
                log_path: log_path.to_path_buf(),
            });
        }
        if started.elapsed() >= timeout {
            child.kill().ok();
            let status = child.wait()?;
            return Ok(FixerRun {
                success: false,
                exit: status.to_string(),
                timed_out: true,
                log_path: log_path.to_path_buf(),
            });
        }
        thread::sleep(Duration::from_millis(250));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_fixer_times_out_and_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let brief = dir.path().join("b");
        let result = dir.path().join("r");
        let cmd = build_command(
            &FixerConfig::Command {
                argv: vec!["sleep".into(), "30".into()],
            },
            dir.path(),
            "p",
            &FixerEnv {
                note_id: "fb-1",
                brief_path: &brief,
                result_path: &result,
                git_dir: dir.path(),
            },
        )
        .unwrap();
        let run = run_fixer(cmd, &dir.path().join("log"), Duration::from_millis(300)).unwrap();
        assert!(run.timed_out && !run.success);
    }

    #[test]
    fn dizzi_runs_its_own_agent_read_only_with_the_answer_in_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let f = |n: &str| dir.path().join(n);
        let (i, s, r) = (f("run/i"), f("run/s"), f("run/r"));
        let files = ReviewFiles {
            instructions: &i,
            schema: &s,
            result: &r,
        };
        let (cmd, stdout) = build_review_command(
            &FixerConfig::Dizzi {
                model: Some("openai:gpt-x".into()),
            },
            dir.path(),
            "-review this",
            &files,
            "DIZZI_REVIEW",
        )
        .unwrap();
        let a: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(!stdout, "the answer lands in --output, not on stdout");
        assert_eq!(cmd.get_program(), std::env::current_exe().unwrap());
        assert_eq!(a[0], "run");
        for flag in [
            "--read-only",
            "--no-daemon",
            "--no-web",
            "--no-mcp",
            "--no-failover",
            "--ephemeral",
            "--plain",
        ] {
            assert!(a.contains(&flag.to_string()), "{flag}: {a:?}");
        }
        assert!(a.contains(&"--prompt=-review this".to_string()), "{a:?}");
        assert!(a
            .windows(2)
            .any(|w| w[0] == "--output" && w[1] == r.display().to_string()));
        assert!(a
            .windows(2)
            .any(|w| w[0] == "--add-dir" && w[1] == f("run").display().to_string()));
        assert!(a.windows(2).any(|w| w == ["--model", "openai:gpt-x"]));
        assert_eq!(cmd.get_current_dir(), Some(dir.path()));
    }

    #[test]
    fn dizzi_fixes_in_the_worktree_and_may_write_the_git_dir() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x");
        let git = dir.path().join("repo/.git");
        let cmd = build_command(
            &FixerConfig::Dizzi { model: None },
            dir.path(),
            "do it",
            &FixerEnv {
                note_id: "fb-1",
                brief_path: &p,
                result_path: &p,
                git_dir: &git,
            },
        )
        .unwrap();
        let a: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(cmd.get_program(), std::env::current_exe().unwrap());
        assert!(!a.contains(&"--read-only".to_string()), "{a:?}");
        assert!(a.contains(&"--no-daemon".to_string()), "{a:?}");
        assert!(a
            .windows(2)
            .any(|w| w[0] == "--add-dir" && w[1] == git.display().to_string()));
        assert!(!a.iter().any(|x| x == "--model"), "{a:?}");
    }

    #[test]
    fn an_unresolved_auto_agent_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x");
        let e = build_command(
            &FixerConfig::Auto,
            dir.path(),
            "do it",
            &FixerEnv {
                note_id: "fb-1",
                brief_path: &p,
                result_path: &p,
                git_dir: &p,
            },
        )
        .err()
        .unwrap();
        assert!(e.to_string().contains("auto"), "{e}");
    }

    #[test]
    fn sleep_commands_are_read_only_and_turn_dizzi_hooks_off() {
        let dir = tempfile::tempdir().unwrap();
        let f = |n: &str| dir.path().join(n);
        let (i, d, s, r) = (f("i"), f("d"), f("s"), f("r"));
        let files = SleepFiles {
            instructions: &i,
            digest: &d,
            schema: &s,
            result: &r,
        };
        let args = |c: &Command| -> Vec<String> {
            c.get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        let (codex, stdout) = build_sleep_command(
            &FixerConfig::Codex { model: None },
            dir.path(),
            "go",
            &files,
        )
        .unwrap();
        let a = args(&codex);
        assert!(!stdout);
        assert!(a.windows(2).any(|w| w == ["-s", "read-only"]), "{a:?}");
        assert!(a
            .windows(2)
            .any(|w| w[0] == "-o" && w[1] == r.display().to_string()));
        assert!(a.contains(&"--ephemeral".to_string()));
        let hooks = codex
            .get_envs()
            .find(|(k, _)| *k == HOOKS_OFF_ENV)
            .and_then(|(_, v)| v);
        assert_eq!(hooks.and_then(|v| v.to_str()), Some("off"));

        let (claude, stdout) = build_sleep_command(
            &FixerConfig::Claude { model: None },
            dir.path(),
            "go",
            &files,
        )
        .unwrap();
        let a = args(&claude);
        assert!(stdout);
        assert!(
            a.windows(2)
                .any(|w| w == ["--allowedTools", "Read,Grep,Glob"]),
            "{a:?}"
        );
        assert!(!a
            .iter()
            .any(|x| x.contains("acceptEdits") || x.contains("bypass")));
    }

    #[test]
    fn codex_command_is_sandboxed_workspace_write() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x");
        let cmd = build_command(
            &FixerConfig::Codex { model: None },
            dir.path(),
            "do it",
            &FixerEnv {
                note_id: "fb-1",
                brief_path: &p,
                result_path: &p,
                git_dir: &p,
            },
        )
        .unwrap();
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(cmd.get_program(), "codex");
        assert!(
            args.windows(2).any(|w| w == ["-s", "workspace-write"]),
            "{args:?}"
        );
        assert_eq!(args.last().map(String::as_str), Some("do it"));
        let roots = args
            .iter()
            .find(|a| a.starts_with("sandbox_workspace_write"))
            .unwrap();
        assert!(
            roots.contains(&p.display().to_string()),
            "git dir writable: {roots}"
        );
    }
}
