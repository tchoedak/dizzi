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
                None => noesis_contracts::paths::user_home()?.join(".cargo"),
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
        FixerConfig::Command { argv } => {
            let (prog, args) = argv.split_first().context("empty fixer argv")?;
            let mut c = Command::new(prog);
            c.args(args);
            c
        }
    };
    cmd.current_dir(worktree)
        .env("NOESIS_NOTE_ID", env.note_id)
        .env("NOESIS_BRIEF", env.brief_path)
        .env("NOESIS_RESULT", env.result_path)
        .stdin(Stdio::null());
    Ok(cmd)
}

pub fn run_fixer(mut cmd: Command, log_path: &Path, timeout: Duration) -> Result<FixerRun> {
    let log = File::create(log_path).with_context(|| format!("create {}", log_path.display()))?;
    cmd.stdout(log.try_clone()?).stderr(log);
    let mut child = cmd.spawn().context("spawn fixer agent")?;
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
