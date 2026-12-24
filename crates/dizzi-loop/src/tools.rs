//! The agent's tools: read, write and edit files inside the workspace, and
//! run shell commands in a sandbox that can write only to the workspace and
//! temporary directories (D6). Each call is described the way Claude Code
//! names it, so dizzid records it as the same kind of episode.

use std::fs;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::SystemTime;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::interrupt::Interrupt;

/// Longest tool output returned to the model, from the end.
pub const MAX_OUTPUT_CHARS: usize = 30_000;
/// Lines a read returns unless asked for fewer.
pub const DEFAULT_READ_LINES: usize = 2_000;
pub const DEFAULT_BASH_SECS: u64 = 120;
pub const MAX_BASH_SECS: u64 = 600;

/// The tool definitions sent with every request. Strict schemas: the API
/// guarantees inputs match them.
pub fn definitions() -> Value {
    json!([
        {
            "name": "read_file",
            "description": "Read a text file in the workspace. Returns numbered lines. Use offset and limit for long files.",
            "strict": true,
            "input_schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["path", "offset", "limit", "full_output"],
                "properties": {
                    "path": {"type": "string", "description": "Path relative to the workspace root, or absolute inside it."},
                    "offset": {"type": ["integer", "null"], "description": "First line to read, 1-based; null for the start."},
                    "limit": {"type": ["integer", "null"], "description": "Lines to read; null for up to 2000."},
                    "full_output": {"type": ["boolean", "null"], "description": "true to see the whole output; null lets dizzi fold what you have already seen (an unchanged reread, the unchanged lines of a rerun)."}
                }
            }
        },
        {
            "name": "write_file",
            "description": "Create or overwrite a file in the workspace with the given content.",
            "strict": true,
            "input_schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["path", "content"],
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"}
                }
            }
        },
        {
            "name": "edit_file",
            "description": "Replace one exact occurrence of old_string with new_string in a workspace file. old_string must occur exactly once; include enough context to make it unique.",
            "strict": true,
            "input_schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["path", "old_string", "new_string"],
                "properties": {
                    "path": {"type": "string"},
                    "old_string": {"type": "string"},
                    "new_string": {"type": "string"}
                }
            }
        },
        {
            "name": "bash",
            "description": "Run a shell command in the workspace root with /bin/sh. It can read anything but write only inside the workspace and temporary directories. Returns the exit code and the end of stdout and stderr combined. Use it for builds, tests, git, grep and listing files.",
            "strict": true,
            "input_schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["command", "timeout_secs", "full_output"],
                "properties": {
                    "command": {"type": "string"},
                    "timeout_secs": {"type": ["integer", "null"], "description": "Seconds before the command is killed; null for 120, at most 600."},
                    "full_output": {"type": ["boolean", "null"], "description": "true to see the whole output; null lets dizzi fold what you have already seen (an unchanged reread, the unchanged lines of a rerun)."}
                }
            }
        }
    ])
}

pub struct Workspace {
    /// Canonical.
    pub root: PathBuf,
    pub sandbox: bool,
    /// Kills a running command when the human interrupts the turn.
    pub interrupt: Interrupt,
    /// The running command's latest output, for a view to show while it
    /// runs. Emptied when a command starts.
    pub live: Live,
    /// The session's MCP servers; their tools run here too, outside the
    /// sandbox. None unless set before the session starts.
    pub mcp: crate::mcp::Mcp,
    /// Changed source paths from the header's existing git status read.
    changed_sources: Vec<PathBuf>,
    /// Files and commands change nothing (`--read-only`): the write tools
    /// refuse and bash writes only temporary directories.
    pub read_only: bool,
    /// Canonical directories beyond the root the file tools may use, and
    /// bash may write unless read-only (`--add-dir`).
    pub dirs: Vec<PathBuf>,
    /// This session's live record (`/ps`): each command's process group is
    /// written there while it runs and while what it left behind lives.
    pub registry: Option<Arc<crate::live::Handle>>,
}

/// The tail of a running command's output.
#[derive(Debug, Clone, Default)]
pub struct Live(Arc<Mutex<String>>);

/// Output kept for the view; a view shows a few lines of it.
const LIVE_CHARS: usize = 4000;

impl Live {
    pub fn text(&self) -> String {
        self.0.lock().map(|s| s.clone()).unwrap_or_default()
    }

    fn clear(&self) {
        if let Ok(mut s) = self.0.lock() {
            s.clear();
        }
    }

    fn push(&self, bytes: &[u8]) {
        if let Ok(mut s) = self.0.lock() {
            s.push_str(&String::from_utf8_lossy(bytes));
            let n = s.chars().count();
            if n > LIVE_CHARS {
                let cut = s.char_indices().nth(n - LIVE_CHARS).map_or(0, |(i, _)| i);
                s.drain(..cut);
            }
        }
    }
}

/// What a call did, for the model and for dizzid.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub content: String,
    pub is_error: bool,
    pub exit_code: Option<i32>,
    /// True only when this tool's own time limit stopped the process group.
    pub timed_out: bool,
    /// True when the human interrupted bash.
    pub interrupted: bool,
    /// Processes left alive in the command's process group after normal exit.
    pub background: Vec<BackgroundProcess>,
    /// Claude Code's name and input shape for the call.
    pub host_tool: String,
    pub host_input: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BackgroundProcess {
    pub pid: u32,
    pub command: String,
}

/// Credentials `dizzi run` reads at startup and its tools never need. They
/// are removed from every command's environment, so nothing the model runs
/// can print them into the conversation or spend them.
pub const HIDDEN_ENV: [&str; 2] = ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"];

/// The text fields each tool cannot run without. Anthropic enforces the
/// schemas (`strict`); other providers' models may send anything, and a
/// missing field must not run as an empty one.
fn check_input(name: &str, input: &Value) -> Result<(), String> {
    let Some(obj) = input.as_object() else {
        let raw = match input {
            Value::String(s) => s.clone(),
            v => v.to_string(),
        };
        let raw: String = raw.chars().take(200).collect();
        return Err(format!("the call's arguments are not a JSON object: {raw}"));
    };
    if name == "git" {
        let ok = obj
            .get("args")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().all(Value::is_string));
        return if ok {
            Ok(())
        } else {
            Err("git needs args as a list of text".into())
        };
    }
    let required: &[&str] = match name {
        "read_file" => &["path"],
        "write_file" => &["path", "content"],
        "edit_file" => &["path", "old_string", "new_string"],
        "bash" => &["command"],
        _ => &[],
    };
    let missing: Vec<&str> = required
        .iter()
        .copied()
        .filter(|k| !obj.get(*k).is_some_and(Value::is_string))
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!("{name} needs {} as text", missing.join(" and ")))
    }
}

/// Kills a command started in its own process group, with everything it
/// started. `child.kill()` alone would leave its children running, holding
/// the output pipe open.
pub(crate) fn kill_group(child: &mut std::process::Child) {
    let group = format!("-{}", child.id());
    let _ = Command::new("/bin/kill")
        .args(["-KILL", "--", &group])
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
    let _ = child.wait();
}

impl Workspace {
    pub fn new(root: &Path, sandbox: bool) -> anyhow::Result<Self> {
        let root = fs::canonicalize(root)?;
        if sandbox && !cfg!(target_os = "macos") {
            anyhow::bail!(
                "the bash sandbox needs macOS (sandbox-exec); run with --no-sandbox to run commands unconfined"
            );
        }
        Ok(Self {
            root,
            sandbox,
            interrupt: Interrupt::default(),
            live: Live::default(),
            mcp: crate::mcp::Mcp::none(),
            changed_sources: Vec::new(),
            read_only: false,
            dirs: Vec::new(),
            registry: None,
        })
    }

    /// Makes the workspace read-only and adds directories beyond the root.
    /// Read-only without the sandbox has no bash, which could write
    /// anywhere: the `git` tool reads instead (`git_definition`).
    pub fn with_access(mut self, read_only: bool, dirs: &[PathBuf]) -> anyhow::Result<Self> {
        self.read_only = read_only;
        self.dirs = dirs
            .iter()
            .map(|d| {
                fs::canonicalize(d).map_err(|e| anyhow::anyhow!("--add-dir {}: {e}", d.display()))
            })
            .collect::<anyhow::Result<_>>()?;
        Ok(self)
    }

    pub(crate) fn changed_sources(&mut self, paths: &[String]) {
        self.changed_sources = paths.iter().map(|p| self.root.join(p)).collect();
    }

    pub(crate) fn stale_build_note(&self, command: &str) -> Option<String> {
        let artifact = command_artifact(command)?;
        let artifact_mtime = fs::metadata(self.root.join(&artifact))
            .and_then(|m| m.modified())
            .ok();
        let changed: Vec<_> = self
            .changed_sources
            .iter()
            .map(|p| {
                let time = fs::metadata(p).and_then(|m| m.modified()).ok();
                (p.to_string_lossy().into_owned(), time)
            })
            .collect();
        stale_artifact_note(command, &artifact, artifact_mtime, &changed)
    }

    /// Resolves a path the model gave, which must stay inside the root,
    /// following symlinks of whatever part already exists.
    pub fn resolve(&self, p: &str) -> Result<PathBuf, String> {
        let raw = Path::new(p);
        let joined = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            self.root.join(raw)
        };
        let mut norm = PathBuf::new();
        for c in joined.components() {
            match c {
                Component::ParentDir => {
                    norm.pop();
                }
                Component::CurDir => {}
                other => norm.push(other),
            }
        }
        let mut existing = norm.as_path();
        let mut rest = Vec::new();
        while !existing.exists() {
            rest.push(existing.file_name().map(|n| n.to_os_string()));
            existing = existing
                .parent()
                .ok_or_else(|| format!("{p}: no such path"))?;
        }
        let mut real = fs::canonicalize(existing).map_err(|e| format!("{p}: {e}"))?;
        for part in rest.into_iter().rev().flatten() {
            real.push(part);
        }
        if !real.starts_with(&self.root) && !self.dirs.iter().any(|d| real.starts_with(d)) {
            return Err(format!(
                "{p} is outside the workspace {}",
                self.root.display()
            ));
        }
        Ok(real)
    }

    pub fn run(&self, name: &str, input: &Value) -> Outcome {
        if self.mcp.owns(name) {
            return self.mcp.call(name, input, &|| self.interrupt.raised());
        }
        if let Err(why) = check_input(name, input) {
            return Outcome {
                content: format!("not run: {why}"),
                is_error: true,
                exit_code: None,
                timed_out: false,
                interrupted: false,
                background: Vec::new(),
                host_tool: name.to_string(),
                host_input: input.clone(),
            };
        }
        let s = |k: &str| input.get(k).and_then(Value::as_str).unwrap_or("");
        let n = |k: &str| input.get(k).and_then(Value::as_u64);
        match name {
            "read_file" => self.read(s("path"), n("offset"), n("limit")),
            "write_file" => self.write(s("path"), s("content")),
            "edit_file" => self.edit(s("path"), s("old_string"), s("new_string")),
            "bash" if self.read_only && !self.sandbox => Outcome {
                content: format!("not run: {NO_BASH}"),
                is_error: true,
                exit_code: None,
                timed_out: false,
                interrupted: false,
                background: Vec::new(),
                host_tool: "Bash".into(),
                host_input: input.clone(),
            },
            "bash" => self.bash(s("command"), n("timeout_secs")),
            "git" if self.read_only => {
                let args: Vec<String> = input["args"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                self.git(&args)
            }
            other => Outcome {
                content: format!("unknown tool {other}"),
                is_error: true,
                exit_code: None,
                timed_out: false,
                interrupted: false,
                background: Vec::new(),
                host_tool: other.to_string(),
                host_input: input.clone(),
            },
        }
    }

    fn file_outcome(tool: &str, path: &Path, r: Result<String, String>) -> Outcome {
        let (content, is_error) = match r {
            Ok(c) => (c, false),
            Err(e) => (e, true),
        };
        Outcome {
            content,
            is_error,
            exit_code: None,
            timed_out: false,
            interrupted: false,
            background: Vec::new(),
            host_tool: tool.to_string(),
            host_input: json!({"file_path": path.display().to_string()}),
        }
    }

    fn read(&self, p: &str, offset: Option<u64>, limit: Option<u64>) -> Outcome {
        let path = match self.resolve(p) {
            Ok(path) => path,
            Err(e) => return Self::file_outcome("Read", Path::new(p), Err(e)),
        };
        let r = fs::read_to_string(&path)
            .map_err(|e| format!("{p}: {e}"))
            .map(|text| {
                let start = offset.unwrap_or(1).max(1) as usize;
                let take = limit.map_or(DEFAULT_READ_LINES, |l| l as usize);
                let total = text.lines().count();
                let mut out: String = text
                    .lines()
                    .enumerate()
                    .skip(start - 1)
                    .take(take)
                    .map(|(i, l)| format!("{:>6}\t{l}\n", i + 1))
                    .collect();
                if start - 1 + take < total {
                    out.push_str(&format!("[{total} lines in all; read more with offset]\n"));
                }
                if out.is_empty() {
                    out = "[empty]\n".into();
                }
                tail(&out)
            });
        Self::file_outcome("Read", &path, r)
    }

    fn write(&self, p: &str, content: &str) -> Outcome {
        if self.read_only {
            return Self::file_outcome("Write", Path::new(p), Err(READ_ONLY.into()));
        }
        let path = match self.resolve(p) {
            Ok(path) => path,
            Err(e) => return Self::file_outcome("Write", Path::new(p), Err(e)),
        };
        let r = path
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::write(&path, content))
            .map(|()| format!("wrote {} ({} bytes)", p, content.len()))
            .map_err(|e| format!("{p}: {e}"));
        Self::file_outcome("Write", &path, r)
    }

    fn edit(&self, p: &str, old: &str, new: &str) -> Outcome {
        if self.read_only {
            return Self::file_outcome("Edit", Path::new(p), Err(READ_ONLY.into()));
        }
        let path = match self.resolve(p) {
            Ok(path) => path,
            Err(e) => return Self::file_outcome("Edit", Path::new(p), Err(e)),
        };
        let r = (|| {
            if old.is_empty() {
                return Err("old_string is empty; use write_file to create a file".to_string());
            }
            let text = fs::read_to_string(&path).map_err(|e| format!("{p}: {e}"))?;
            match text.matches(old).count() {
                0 => Err(format!("old_string does not occur in {p}")),
                1 => {
                    fs::write(&path, text.replacen(old, new, 1))
                        .map_err(|e| format!("{p}: {e}"))?;
                    Ok(format!("edited {p}"))
                }
                k => Err(format!(
                    "old_string occurs {k} times in {p}; include more context to make it unique"
                )),
            }
        })();
        Self::file_outcome("Edit", &path, r)
    }

    fn bash(&self, command: &str, timeout: Option<u64>) -> Outcome {
        let secs = timeout.unwrap_or(DEFAULT_BASH_SECS).clamp(1, MAX_BASH_SECS);
        let host_input = json!({"command": command});
        let mut cmd = if self.sandbox {
            let mut c = Command::new("/usr/bin/sandbox-exec");
            c.arg("-p").arg(self.seatbelt_profile()).arg("/bin/sh");
            c
        } else {
            Command::new("/bin/sh")
        };
        for k in HIDDEN_ENV {
            cmd.env_remove(k);
        }
        // Its own process group: the terminal's Ctrl-C reaches only dizzi,
        // which decides what to kill, and a kill takes the command's
        // children with it.
        cmd.process_group(0);
        cmd.arg("-c").arg(format!("exec 2>&1\n{command}"));
        self.supervise(cmd, secs, host_input)
    }

    /// Runs a read-only git command: a subcommand from `GIT_READS`, with
    /// arguments `check_git_args` passed. The shell only merges stderr into
    /// the output; each argument reaches git as one word, never parsed.
    fn git(&self, args: &[String]) -> Outcome {
        let host_input = json!({"command": format!("git {}", args.join(" "))});
        if let Err(why) = self.check_git_args(args) {
            return Outcome {
                content: format!("not run: {why}"),
                is_error: true,
                exit_code: None,
                timed_out: false,
                interrupted: false,
                background: Vec::new(),
                host_tool: "Bash".into(),
                host_input,
            };
        }
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "exec 2>&1; exec git \"$@\"", "git"])
            .args(["--no-pager", "-c", "core.fsmonitor=false"])
            .arg(&args[0]);
        if matches!(args[0].as_str(), "diff" | "show" | "log") {
            cmd.args(["--no-ext-diff", "--no-textconv"]);
        }
        cmd.args(&args[1..])
            // `status` refreshes the index when it can; this keeps it from
            // writing.
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_PAGER", "cat")
            .env_remove("GIT_EXTERNAL_DIFF");
        for k in HIDDEN_ENV {
            cmd.env_remove(k);
        }
        cmd.process_group(0);
        self.supervise(cmd, DEFAULT_BASH_SECS, host_input)
    }

    /// Why a git call is refused, if it is: a subcommand that is not a read,
    /// an option that writes a file, reads outside the repo or runs a
    /// program (also abbreviated, as git accepts), or an argument naming a
    /// path outside the workspace (`git diff` compares such paths directly).
    fn check_git_args(&self, args: &[String]) -> Result<(), String> {
        let (sub, rest) = args
            .split_first()
            .ok_or("git needs a subcommand first in args")?;
        if !GIT_READS.contains(&sub.as_str()) {
            return Err(format!(
                "git {sub} is not allowed; this session is read-only and git runs only {}",
                GIT_READS.join(", ")
            ));
        }
        let mut options = true;
        for a in rest {
            if options && a == "--" {
                options = false;
                continue;
            }
            if options && a.starts_with("--") {
                let name = a.split('=').next().unwrap_or(a);
                if name.len() > 2 && GIT_DENIED.iter().any(|d| d.starts_with(name)) {
                    return Err(format!(
                        "git option {name} can write a file, read outside the repo or run a program"
                    ));
                }
                continue;
            }
            if options && a.len() > 1 && a.starts_with('-') {
                // -O names a pager program (grep) or an order file (diff).
                if a.contains('O') {
                    return Err(format!("git option {a} can run a program or read a file"));
                }
                continue;
            }
            if let Err(e) = self.resolve(a) {
                if e.contains("outside the workspace") {
                    return Err(format!("{a} is outside the workspace"));
                }
            }
        }
        Ok(())
    }

    /// Runs `cmd` (its stdout is the call's output) with a time limit and
    /// the human's interrupt, as one call's outcome.
    fn supervise(&self, mut cmd: Command, secs: u64, host_input: Value) -> Outcome {
        let fail = |e: String| Outcome {
            content: e,
            is_error: true,
            exit_code: None,
            timed_out: false,
            interrupted: false,
            background: Vec::new(),
            host_tool: "Bash".into(),
            host_input: host_input.clone(),
        };
        cmd.current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return fail(format!("could not start the command: {e}")),
        };
        let pgid = child.id();
        let mut registry_error = None;
        if let Some(r) = &self.registry {
            let command = host_input["command"].as_str().unwrap_or_default();
            if let Err(e) = r.started(pgid, command) {
                registry_error = Some(format!("{e:#}"));
            }
        }
        let outcome = self.wait(child, secs, host_input);
        if let Some(r) = &self.registry {
            if let Err(e) = r.finished(pgid, &outcome.background) {
                registry_error.get_or_insert(format!("{e:#}"));
            }
        }
        match registry_error {
            None => outcome,
            Some(e) => Outcome {
                content: format!(
                    "{}\n[could not update the /ps record: {e}]",
                    outcome.content
                ),
                ..outcome
            },
        }
    }

    /// Waits for a started command under the time limit and the interrupt.
    fn wait(&self, mut child: std::process::Child, secs: u64, host_input: Value) -> Outcome {
        let fail = |e: String| Outcome {
            content: e,
            is_error: true,
            exit_code: None,
            timed_out: false,
            interrupted: false,
            background: Vec::new(),
            host_tool: "Bash".into(),
            host_input: host_input.clone(),
        };
        let mut stdout = child.stdout.take().expect("piped stdout");
        let (done, output) = mpsc::channel();
        self.live.clear();
        let live = self.live.clone();
        thread::spawn(move || {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                match stdout.read(&mut chunk) {
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        live.push(&chunk[..n]);
                    }
                }
            }
            let _ = done.send(buf);
        });
        // Done when the command has exited and its output is closed. A
        // background child can hold the output open after the shell exits,
        // so the timeout and the interrupt apply until both are true.
        let started = Instant::now();
        let mut status = None;
        let mut out = None;
        // (interrupted, when) once the group was killed.
        let mut killed: Option<(bool, Instant)> = None;
        loop {
            if status.is_none() && killed.is_none() {
                match child.try_wait() {
                    Ok(s) => status = s,
                    Err(e) => {
                        kill_group(&mut child);
                        return fail(format!("waiting for the command failed: {e}"));
                    }
                }
            }
            if out.is_none() {
                // Returns as soon as the output closes, so the 50ms is only
                // how often the timeout and the interrupt are checked.
                match output.recv_timeout(Duration::from_millis(50)) {
                    Ok(b) => out = Some(b),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => out = Some(Vec::new()),
                }
            } else {
                // Output closed before the shell exited (it redirected its
                // own output, or is about to be reaped): poll the status
                // often enough to return promptly, without spinning.
                thread::sleep(Duration::from_millis(2));
            }
            match killed {
                // A process that left the group can keep the pipe open; its
                // output is given up after a grace period.
                Some((_, at)) if out.is_none() && at.elapsed() >= Duration::from_secs(2) => {
                    out = Some(Vec::new())
                }
                Some(_) if out.is_some() => break,
                None if out.is_some() && status.is_some() => break,
                None if self.interrupt.raised() => {
                    kill_group(&mut child);
                    killed = Some((true, Instant::now()));
                }
                None if started.elapsed() >= Duration::from_secs(secs) => {
                    kill_group(&mut child);
                    killed = Some((false, Instant::now()));
                }
                _ => {}
            }
        }
        let out = String::from_utf8_lossy(&out.unwrap_or_default()).into_owned();
        let interrupted = killed.is_some_and(|(i, _)| i);
        let timed_out = killed.is_some_and(|(i, _)| !i);
        let status = if killed.is_some() { None } else { status };
        match status {
            None => Outcome {
                content: if interrupted {
                    format!("{}\n[killed: the human interrupted the turn]", tail(&out))
                } else {
                    format!("{}\n[stopped: this tool call's {secs}s limit was reached; the command and everything it started were killed]", tail(&out))
                },
                is_error: true,
                exit_code: None,
                timed_out,
                interrupted,
                background: Vec::new(),
                host_tool: "Bash".into(),
                host_input,
            },
            Some(st) => {
                let code = st.code();
                let mut content = format!(
                    "{}[exit {}]",
                    tail(&out),
                    code.map_or("signal".to_string(), |c| c.to_string())
                );
                let (background, check_error) = match background_processes(child.id()) {
                    Ok(processes) => (processes, None),
                    Err(e) => (Vec::new(), Some(e)),
                };
                if !background.is_empty() {
                    let list = background
                        .iter()
                        .map(|p| format!("pid {} ({})", p.pid, p.command))
                        .collect::<Vec<_>>()
                        .join(", ");
                    content = format!("{}\n[still running in the background: {list}]", content);
                }
                if let Some(error) = check_error {
                    content = format!(
                        "{}\n[could not check background processes: {error}]",
                        content
                    );
                }
                Outcome {
                    content,
                    is_error: code != Some(0),
                    exit_code: code,
                    timed_out: false,
                    interrupted: false,
                    background,
                    host_tool: "Bash".into(),
                    host_input,
                }
            }
        }
    }
}

fn command_artifact(command: &str) -> Option<String> {
    command.split([';', '|', '&', '\n']).find_map(|segment| {
        let segment = segment.trim_start();
        let mut words = segment.split_whitespace();
        let mut word = words.next()?;
        while matches!(word, "exec" | "command") {
            word = words.next()?;
        }
        let word = word.trim_matches(|c: char| matches!(c, '\'' | '"' | '`' | ',' | '(' | ')'));
        let normalized = word.strip_prefix("./").unwrap_or(word);
        let parts: Vec<_> = normalized.split('/').collect();
        if word.starts_with('/')
            || !(parts.starts_with(&["target", "debug"])
                || parts.starts_with(&["target", "release"]))
            || parts.len() < 3
        {
            return None;
        }
        Some(parts.join("/"))
    })
}

fn stale_artifact_note(
    command: &str,
    artifact: &str,
    artifact_mtime: Option<SystemTime>,
    changed: &[(String, Option<SystemTime>)],
) -> Option<String> {
    if !command_artifact(command).is_some_and(|found| found == artifact) {
        return None;
    }
    let built = artifact_mtime?;
    let stale: Vec<_> = changed
        .iter()
        .filter_map(|(path, modified)| {
            modified.filter(|time| *time > built).map(|_| {
                Path::new(path)
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            })
        })
        .collect();
    if stale.is_empty() {
        return None;
    }
    let names = stale.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
    let more = stale.len().saturating_sub(3);
    Some(format!(
        "[note: {artifact} is older than {} changed source file{} ({names}{})]",
        stale.len(),
        if stale.len() == 1 { "" } else { "s" },
        if more > 0 {
            format!(", +{more} more")
        } else {
            String::new()
        }
    ))
}

/// Inspect the command's process group after its shell exits. The shell was
/// created with process_group(0), so its PID is also the process group ID.
fn background_processes(pgid: u32) -> Result<Vec<BackgroundProcess>, String> {
    let group = format!("-{pgid}");
    let probe = Command::new("/bin/kill")
        .args(["-0", "--", &group])
        .output()
        .map_err(|e| format!("could not run /bin/kill: {e}"))?;
    if !probe.status.success() {
        let detail = String::from_utf8_lossy(&probe.stderr)
            .trim()
            .to_ascii_lowercase();
        if detail.contains("no such process") || detail.contains("not found") {
            return Ok(Vec::new());
        }
        return Err(format!(
            "/bin/kill -0 failed: {}",
            diagnostic(&probe.stderr)
        ));
    }
    let output = Command::new("/bin/ps")
        .args(["-A", "-o", "pid=,pgid=,command="])
        .output()
        .map_err(|e| format!("could not run /bin/ps: {e}"))?;
    if !output.status.success() {
        return Err(format!("/bin/ps failed: {}", diagnostic(&output.stderr)));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse::<u32>().ok()?;
            let process_group = fields.next()?.parse::<u32>().ok()?;
            if process_group != pgid {
                return None;
            }
            let command = fields.collect::<Vec<_>>().join(" ");
            (!command.is_empty()).then_some(BackgroundProcess { pid, command })
        })
        .collect())
}

fn diagnostic(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        "no diagnostic returned".into()
    } else {
        line.chars().take(160).collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessState {
    Alive,
    Exited,
    Unknown,
}

/// Check known PIDs once per header when there are tracked background jobs.
/// PID reuse can make an exited job appear alive if its PID is recycled.
pub fn check_processes(pids: &[u32]) -> Result<Vec<(u32, ProcessState)>, String> {
    if pids.is_empty() {
        return Ok(Vec::new());
    }
    let list = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let output = Command::new("/bin/ps")
        .args(["-o", "pid=", "-p", &list])
        .output()
        .map_err(|e| format!("could not run /bin/ps: {e}"))?;
    // `ps -p` exits 1, saying nothing, when none of the pids exist: every
    // job has exited, which is an answer, not a failure.
    if !output.status.success() && !output.stderr.is_empty() {
        return Err(format!("/bin/ps failed: {}", diagnostic(&output.stderr)));
    }
    let alive: std::collections::HashSet<u32> = String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .filter_map(|pid| pid.parse().ok())
        .collect();
    Ok(pids
        .iter()
        .map(|pid| {
            (
                *pid,
                if alive.contains(pid) {
                    ProcessState::Alive
                } else {
                    ProcessState::Exited
                },
            )
        })
        .collect())
}

/// Seatbelt profile: everything allowed except writing files outside the
/// workspace, temporary directories and tool caches.
/// Where dizzi keeps its credentials (`<provider>-key`, MCP logins as
/// `mcp-<server>-key`, keys saved by /mcp as `mcp-<server>.header-key`, and
/// `mcp.toml`, which can hold tokens): commands may
/// not read them, even though the sandbox otherwise allows reads anywhere.
pub fn key_dirs() -> Vec<PathBuf> {
    match std::env::var("HOME") {
        Ok(h) if !h.is_empty() => vec![PathBuf::from(h).join(".dizzi")],
        _ => Vec::new(),
    }
}

/// The git subcommands a read-only session without the sandbox may run.
const GIT_READS: [&str; 7] = [
    "diff",
    "show",
    "log",
    "status",
    "grep",
    "ls-files",
    "rev-parse",
];

/// Long options refused in any git call, and any abbreviation of them.
const GIT_DENIED: [&str; 7] = [
    "--output",
    "--no-index",
    "--ext-diff",
    "--textconv",
    "--open-files-in-pager",
    "--orderfile",
    "--contents",
];

/// What bash answers in a read-only session without the sandbox.
const NO_BASH: &str = "this session is read-only and has no sandbox, so there is no shell; use read_file, and the git tool to search (git grep), list files (git ls-files) and read history";

/// The `git` tool, offered instead of bash in a read-only session without
/// the sandbox.
pub fn git_definition() -> Value {
    json!({
        "name": "git",
        "description": "Run a read-only git command in the workspace root: diff, show, log, status, grep, ls-files or rev-parse, with its arguments as a list. Search with grep (add --untracked for new files), list files with ls-files. Options that write files, read outside the repo or run programs are refused. Returns the exit code and the end of the output.",
        "strict": true,
        "input_schema": {
            "type": "object",
            "additionalProperties": false,
            "required": ["args", "full_output"],
            "properties": {
                "args": {"type": "array", "items": {"type": "string"}, "description": "The subcommand, then its arguments, e.g. [\"diff\", \"HEAD~1\", \"--stat\"]."},
                "full_output": {"type": ["boolean", "null"], "description": "true to see the whole output; null lets dizzi fold what you have already seen (an unchanged reread, the unchanged lines of a rerun)."}
            }
        }
    })
}

/// What a write tool answers in a read-only session.
const READ_ONLY: &str =
    "not run: this session is read-only; it can read and run commands but change nothing";

impl Workspace {
    /// The Seatbelt profile bash runs under: writes to the root and the
    /// added dirs (denied when read-only), temporary dirs and tool caches.
    pub fn seatbelt_profile(&self) -> String {
        let roots: Vec<PathBuf> = std::iter::once(self.root.clone())
            .chain(self.dirs.iter().cloned())
            .collect();
        profile(&roots, self.read_only, &key_dirs())
    }
}

/// `s` as a literal inside a Seatbelt regex.
fn regex_literal(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if "\\.^$|?*+()[]{}\"".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn quote(p: &str) -> String {
    p.replace('\\', "\\\\").replace('"', "\\\"")
}

/// `roots` are writable besides temporary dirs. Read-only, they are denied
/// last, so a root inside a temporary dir stays unwritten too (the last
/// matching rule wins), and tool caches are not writable.
fn profile(roots: &[PathBuf], read_only: bool, key_dirs: &[PathBuf]) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    let mut writable: Vec<String> = if read_only {
        Vec::new()
    } else {
        roots.iter().map(|r| r.display().to_string()).collect()
    };
    writable.extend([
        "/private/tmp".to_string(),
        "/private/var/folders".into(),
        "/dev".into(),
    ]);
    if let Ok(t) = std::env::var("TMPDIR") {
        if let Ok(t) = fs::canonicalize(t) {
            writable.push(t.display().to_string());
        }
    }
    for cache in [".cargo", ".cache", ".npm", ".rustup"] {
        if !home.is_empty() && !read_only {
            writable.push(format!("{home}/{cache}"));
        }
    }
    let paths: String = writable
        .iter()
        .map(|p| format!(" (subpath \"{}\")", quote(p)))
        .collect();
    let mut p =
        format!("(version 1)\n(allow default)\n(deny file-write*)\n(allow file-write*{paths})\n");
    if !key_dirs.is_empty() {
        let files: String = key_dirs
            .iter()
            .map(|d| {
                format!(
                    " (regex #\"^{}/([^/]*-key|mcp\\.toml)$\")",
                    regex_literal(&d.display().to_string())
                )
            })
            .collect();
        p.push_str(&format!("(deny file-read* file-write*{files})\n"));
    }
    if read_only && !roots.is_empty() {
        let denied: String = roots
            .iter()
            .map(|r| format!(" (subpath \"{}\")", quote(&r.display().to_string())))
            .collect();
        p.push_str(&format!("(deny file-write*{denied})\n"));
    }
    p
}

/// The end of `s`, at most `MAX_OUTPUT_CHARS` characters.
fn tail(s: &str) -> String {
    let n = s.chars().count();
    if n <= MAX_OUTPUT_CHARS {
        return s.to_string();
    }
    let kept: String = s.chars().skip(n - MAX_OUTPUT_CHARS).collect();
    format!("[... {} characters cut]\n{kept}", n - MAX_OUTPUT_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn ws(sandbox: bool) -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("repo/src")).unwrap();
        fs::write(dir.path().join("repo/src/a.rs"), "fn a() {}\nfn b() {}\n").unwrap();
        let w = Workspace::new(&dir.path().join("repo"), sandbox).unwrap();
        (dir, w)
    }

    #[test]
    fn files_are_read_written_and_edited_inside_the_root_only() {
        let (dir, w) = ws(false);
        let r = w.run(
            "read_file",
            &json!({"path": "src/a.rs", "offset": 2, "limit": null}),
        );
        assert_eq!(r.content, "     2\tfn b() {}\n");
        assert_eq!(r.host_tool, "Read");
        assert!(r.host_input["file_path"]
            .as_str()
            .unwrap()
            .ends_with("repo/src/a.rs"));

        let e = w.run(
            "edit_file",
            &json!({"path": "src/a.rs", "old_string": "fn b", "new_string": "fn c"}),
        );
        assert!(!e.is_error, "{e:?}");
        assert_eq!(
            fs::read_to_string(w.root.join("src/a.rs")).unwrap(),
            "fn a() {}\nfn c() {}\n"
        );
        let twice = w.run(
            "edit_file",
            &json!({"path": "src/a.rs", "old_string": "fn ", "new_string": "x"}),
        );
        assert!(
            twice.is_error && twice.content.contains("occurs 2 times"),
            "{twice:?}"
        );

        let wr = w.run(
            "write_file",
            &json!({"path": "new/dir/b.txt", "content": "hi"}),
        );
        assert!(!wr.is_error && w.root.join("new/dir/b.txt").exists());

        for escape in ["../outside.txt", "/etc/hosts", "src/../../x"] {
            let o = w.run("write_file", &json!({"path": escape, "content": "x"}));
            assert!(
                o.is_error && o.content.contains("outside the workspace"),
                "{escape}: {o:?}"
            );
        }
        std::os::unix::fs::symlink(dir.path(), w.root.join("link")).unwrap();
        let o = w.run(
            "write_file",
            &json!({"path": "link/evil.txt", "content": "x"}),
        );
        assert!(o.is_error, "a symlink out is refused: {o:?}");
    }

    #[test]
    fn bash_reports_exit_codes_and_timeouts() {
        let (_d, w) = ws(false);
        let ok = w.run(
            "bash",
            &json!({"command": "echo hi; echo err >&2 # a comment", "timeout_secs": null}),
        );
        assert_eq!((ok.exit_code, ok.is_error), (Some(0), false));
        assert!(
            ok.content.contains("hi")
                && ok.content.contains("err")
                && ok.content.ends_with("[exit 0]")
        );
        let bad = w.run("bash", &json!({"command": "exit 3", "timeout_secs": null}));
        assert_eq!((bad.exit_code, bad.is_error), (Some(3), true));
        let slow = w.run("bash", &json!({"command": "sleep 5", "timeout_secs": 1}));
        assert!(
            slow.is_error
                && slow.timed_out
                && slow.content.contains("[stopped: this tool call's 1s limit was reached; the command and everything it started were killed]"),
            "{slow:?}"
        );
        assert!(slow.timed_out && !slow.interrupted, "{slow:?}");
    }

    #[test]
    fn stale_build_note_requires_an_explicit_repo_artifact_and_older_mtime() {
        use std::time::{Duration, UNIX_EPOCH};
        let built = UNIX_EPOCH + Duration::from_secs(10);
        let changed = UNIX_EPOCH + Duration::from_secs(20);
        let files = vec![
            ("src/focus.rs".to_string(), Some(changed)),
            ("src/deleted.rs".to_string(), None),
        ];
        assert_eq!(
            stale_artifact_note(
                "./target/debug/dizzi bench run",
                "target/debug/dizzi",
                Some(built),
                &files
            ),
            Some(
                "[note: target/debug/dizzi is older than 1 changed source file (focus.rs)]".into()
            )
        );
        assert_eq!(
            command_artifact("cd subdir && ./target/release/check"),
            Some("target/release/check".into())
        );
        assert_eq!(
            stale_artifact_note("cargo run", "target/debug/dizzi", Some(built), &files),
            None
        );
        assert_eq!(
            stale_artifact_note(
                "echo target/debug/dizzi",
                "target/debug/dizzi",
                Some(built),
                &files
            ),
            None
        );
        assert_eq!(
            stale_artifact_note(
                "target/debug/dizzi",
                "target/debug/dizzi",
                Some(changed),
                &files
            ),
            None
        );
    }

    #[test]
    fn a_detached_child_is_reported_with_its_pid_and_command() {
        let (_d, w) = ws(false);
        let r = w.run(
            "bash",
            &json!({"command": "sleep 30 >/dev/null 2>&1 &", "timeout_secs": 3}),
        );
        assert!(!r.is_error, "{r:?}");
        assert_eq!(r.background.len(), 1, "{r:?}");
        assert!(r.background[0].pid > 0);
        assert!(r.background[0].command.contains("sleep 30"), "{r:?}");
        assert!(
            r.content.contains(&format!(
                "[still running in the background: pid {} (",
                r.background[0].pid
            )),
            "{r:?}"
        );
        let killed = Command::new("/bin/sh")
            .arg("-c")
            .arg("kill -TERM \"$1\"")
            .arg("dizzi-test")
            .arg(r.background[0].pid.to_string())
            .status()
            .unwrap();
        assert!(killed.success(), "failed to clean up the test child");
    }

    #[test]
    fn a_launcher_child_is_found_without_writing_diagnostics_to_redirected_stdout() {
        let (_d, w) = ws(false);
        let launcher = w.root.join("start-sweep.sh");
        fs::write(&launcher, "#!/bin/sh\nnohup sleep 30 > sweep.log 2>&1 &\n").unwrap();
        let mut permissions = fs::metadata(&launcher).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&launcher, permissions).unwrap();
        let r = w.run(
            "bash",
            &json!({"command": "exec > run.log 2>&1; ./start-sweep.sh", "timeout_secs": 3}),
        );
        assert!(!r.background.is_empty(), "launcher child was missed: {r:?}");
        assert!(
            r.content.contains("[still running in the background:"),
            "{r:?}"
        );
        let log = fs::read_to_string(w.root.join("run.log")).unwrap();
        assert!(
            log.is_empty(),
            "internal diagnostics entered run.log: {log:?}"
        );
        for process in &r.background {
            let _ = Command::new("/bin/kill")
                .arg(process.pid.to_string())
                .status();
        }
    }

    #[test]
    fn an_exit_trap_or_exec_command_does_not_add_a_false_check_failure() {
        let (_d, w) = ws(false);
        for command in ["exec true", "trap 'echo user trap' EXIT; true"] {
            let r = w.run("bash", &json!({"command": command, "timeout_secs": 3}));
            assert_eq!(r.exit_code, Some(0), "{r:?}");
            assert!(r.background.is_empty(), "{r:?}");
            assert!(
                !r.content.contains("could not check background processes"),
                "{r:?}"
            );
        }
    }

    #[test]
    fn process_liveness_uses_one_ps_pid_query() {
        let own = std::process::id();
        let mut exited = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let exited_pid = exited.id();
        exited.kill().unwrap();
        exited.wait().unwrap();
        let states = check_processes(&[own, exited_pid]).unwrap();
        assert_eq!(states[0], (own, ProcessState::Alive), "{states:?}");
        assert_eq!(states[1], (exited_pid, ProcessState::Exited), "{states:?}");
    }

    #[test]
    fn a_kill_takes_the_commands_children_with_it() {
        let (_d, w) = ws(false);
        let started = Instant::now();
        let r = w.run(
            "bash",
            &json!({"command": "(sleep 2; touch late.txt) & sleep 30", "timeout_secs": 1}),
        );
        assert!(
            r.timed_out && r.content.contains("this tool call's 1s limit was reached"),
            "{r:?}"
        );
        // The background child held the output pipe; it died with the group.
        assert!(started.elapsed() < Duration::from_millis(1900));
        thread::sleep(Duration::from_millis(1500));
        assert!(!w.root.join("late.txt").exists());
    }

    #[test]
    fn a_background_child_holding_the_output_cannot_outlast_the_timeout_or_an_interrupt() {
        let (_d, w) = ws(false);
        let started = Instant::now();
        let r = w.run(
            "bash",
            &json!({"command": "sleep 30 & exit 0", "timeout_secs": 1}),
        );
        assert!(
            r.timed_out && r.content.contains("this tool call's 1s limit was reached"),
            "{r:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(3));

        let i = w.interrupt.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            i.raise();
        });
        let started = Instant::now();
        let r = w.run(
            "bash",
            &json!({"command": "sleep 30 & exit 0", "timeout_secs": null}),
        );
        assert!(r.content.contains("the human interrupted"), "{r:?}");
        assert!(r.interrupted && !r.timed_out, "{r:?}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_sandbox_lets_commands_write_only_inside_the_workspace() {
        // A nested sandbox (as when dizzi itself runs these tests) forbids
        // sandbox-exec. These tests need it runnable, so they skip here
        // rather than fail on the environment.
        let probe = Command::new("/usr/bin/sandbox-exec")
            .args(["-p", "(version 1)(allow default)", "true"])
            .output();
        match probe {
            Ok(o) if o.status.success() => {}
            _ => {
                eprintln!("skipped: /usr/bin/sandbox-exec cannot run in a nested sandbox");
                return;
            }
        }
        let (_dir, w) = ws(true);
        let inside = w.run(
            "bash",
            &json!({"command": "echo x > inside.txt", "timeout_secs": null}),
        );
        assert_eq!(inside.exit_code, Some(0), "{inside:?}");
        // Temporary directories are writable, so the target is in $HOME,
        // which is not.
        let target = PathBuf::from(std::env::var("HOME").unwrap()).join(format!(
            ".dizzi-sandbox-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let outside = w.run(
            "bash",
            &json!({"command": format!("echo x > {}", target.display()), "timeout_secs": null}),
        );
        let escaped = target.exists();
        let _ = fs::remove_file(&target);
        assert!(outside.is_error && !escaped, "{outside:?}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_sandbox_cannot_read_dizzi_credentials() {
        // sandbox-exec is refused inside a nested sandbox (as when dizzi
        // runs its own tests); these assertions need it runnable, so the
        // test skips here rather than fail on the environment.
        let probe = Command::new("/usr/bin/sandbox-exec")
            .args(["-p", "(version 1)(allow default)", "true"])
            .output();
        match probe {
            Ok(o) if o.status.success() => {}
            _ => {
                eprintln!("skipped: /usr/bin/sandbox-exec cannot run in a nested sandbox");
                return;
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        // A dot in the path must not match any character.
        let keys = root.join("d.zzi");
        fs::create_dir(&keys).unwrap();
        let lookalike = root.join("dxzzi");
        fs::create_dir(&lookalike).unwrap();
        let other = keys.join("key-notes.txt");
        fs::write(&other, "o").unwrap();
        fs::write(lookalike.join("x-key"), "l").unwrap();
        let cat = |f: &Path| {
            Command::new("/usr/bin/sandbox-exec")
                .arg("-p")
                .arg(profile(
                    std::slice::from_ref(&root),
                    false,
                    std::slice::from_ref(&keys),
                ))
                .args(["/bin/cat"])
                .arg(f)
                .output()
                .unwrap()
        };
        for name in ["anthropic-key", "openrouter-key", "mcp-docs.header-key"] {
            let secret = keys.join(name);
            fs::write(&secret, "s").unwrap();
            let denied = cat(&secret);
            assert!(
                !denied.status.success() && denied.stdout.is_empty(),
                "{name}: {denied:?}"
            );
        }
        assert_eq!(cat(&other).stdout, b"o", "other reads still work");
        assert_eq!(cat(&lookalike.join("x-key")).stdout, b"l");
        let toml = keys.join("mcp.toml");
        fs::write(&toml, "t").unwrap();
        assert!(cat(&toml).stdout.is_empty(), "the MCP config holds tokens");
        fs::write(keys.join("mcp.toml.bak"), "b").unwrap();
        assert_eq!(cat(&keys.join("mcp.toml.bak")).stdout, b"b");
        let ws = Workspace::new(&root, true).unwrap();
        assert!(ws
            .seatbelt_profile()
            .contains(r"\.dizzi/([^/]*-key|mcp\.toml)$"));
    }

    #[test]
    fn calls_without_their_arguments_are_refused_not_run_empty() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::new(dir.path(), false).unwrap();
        let o = ws.run("bash", &json!("{oops"));
        assert!(
            o.is_error && o.content.contains("not a JSON object: {oops"),
            "{}",
            o.content
        );
        let o = ws.run("write_file", &json!({"path": "a.txt"}));
        assert!(
            o.is_error && o.content.contains("needs content as text"),
            "{}",
            o.content
        );
        assert!(!dir.path().join("a.txt").exists());
        let o = ws.run("bash", &json!({"command": null}));
        assert!(o.content.contains("needs command"), "{}", o.content);
        assert!(
            !ws.run("bash", &json!({"command": "true", "timeout_secs": null}))
                .is_error
        );
    }

    #[test]
    fn a_read_only_workspace_reads_but_never_writes() {
        // The file tools' refusal needs no sandbox; this runs on Linux too.
        let (dir, w) = ws(false);
        let extra = dir.path().join("run");
        fs::create_dir(&extra).unwrap();
        fs::write(extra.join("brief.md"), "the brief\n").unwrap();
        let w = w.with_access(true, std::slice::from_ref(&extra)).unwrap();
        let r = w.run(
            "read_file",
            &json!({"path": extra.join("brief.md"), "offset": null, "limit": null}),
        );
        assert_eq!(r.content, "     1\tthe brief\n", "an added dir is readable");
        for (tool, input) in [
            ("write_file", json!({"path": "b.txt", "content": "x"})),
            (
                "edit_file",
                json!({"path": "src/a.rs", "old_string": "fn a", "new_string": "fn z"}),
            ),
            (
                "write_file",
                json!({"path": extra.join("c.txt"), "content": "x"}),
            ),
        ] {
            let o = w.run(tool, &input);
            assert!(
                o.is_error && o.content.contains("read-only"),
                "{tool}: {o:?}"
            );
        }
        assert!(!w.root.join("b.txt").exists() && !extra.join("c.txt").exists());
        assert_eq!(
            fs::read_to_string(w.root.join("src/a.rs")).unwrap(),
            "fn a() {}\nfn b() {}\n"
        );
    }

    #[test]
    fn added_dirs_are_usable_and_others_stay_outside() {
        let (dir, w) = ws(false);
        let extra = dir.path().join("gitdir");
        fs::create_dir(&extra).unwrap();
        let w = w.with_access(false, std::slice::from_ref(&extra)).unwrap();
        let o = w.run(
            "write_file",
            &json!({"path": extra.join("x"), "content": "hi"}),
        );
        assert!(!o.is_error, "{o:?}");
        let o = w.run(
            "write_file",
            &json!({"path": dir.path().join("elsewhere"), "content": "x"}),
        );
        assert!(
            o.is_error && o.content.contains("outside the workspace"),
            "{o:?}"
        );
    }

    /// A git repo with one commit and an uncommitted change, read-only
    /// without the sandbox: the setup off macOS.
    fn unsandboxed_read_only() -> (tempfile::TempDir, Workspace) {
        let (dir, w) = ws(false);
        let git = |args: &[&str]| {
            let o = Command::new("git")
                .args(args)
                .current_dir(&w.root)
                .output()
                .unwrap();
            assert!(o.status.success(), "git {args:?}: {o:?}");
        };
        git(&["init", "-q"]);
        git(&["-c", "user.email=t@t", "-c", "user.name=t", "add", "."]);
        git(&[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-qm",
            "one",
        ]);
        fs::write(w.root.join("src/a.rs"), "fn a() {}\nfn z() {}\n").unwrap();
        let w = w.with_access(true, &[]).unwrap();
        (dir, w)
    }

    fn git_call(w: &Workspace, args: &[&str]) -> Outcome {
        w.run("git", &json!({"args": args, "full_output": null}))
    }

    #[test]
    fn read_only_without_the_sandbox_reads_through_git_and_never_runs_bash() {
        let (_dir, w) = unsandboxed_read_only();
        let o = w.run(
            "bash",
            &json!({"command": "touch x", "timeout_secs": null, "full_output": null}),
        );
        assert!(o.is_error && o.content.contains("read-only"), "{o:?}");
        assert!(!w.root.join("x").exists());

        let d = git_call(&w, &["diff"]);
        assert!(!d.is_error && d.content.contains("+fn z() {}"), "{d:?}");
        assert_eq!(d.host_tool, "Bash");
        assert_eq!(d.host_input["command"], "git diff");
        let g = git_call(&w, &["grep", "-n", "fn a"]);
        assert!(g.content.contains("src/a.rs:1:fn a() {}"), "{g:?}");
        let l = git_call(&w, &["ls-files"]);
        assert!(l.content.contains("src/a.rs"), "{l:?}");
    }

    #[test]
    fn the_git_tool_refuses_writes_reads_outside_and_programs() {
        let (dir, w) = unsandboxed_read_only();
        let outside = dir.path().join("secret-key");
        fs::write(&outside, "s3").unwrap();
        let out = outside.display().to_string();
        let cases: Vec<Vec<&str>> = vec![
            vec!["commit", "-am", "x"],
            vec!["checkout", "."],
            vec!["-C", "/", "status"],
            vec![],
            vec!["diff", "--output=o.txt"],
            vec!["diff", "--outp=o.txt"],
            vec!["log", "-p", "--output", "o.txt"],
            vec!["diff", "--no-index", "a", "b"],
            vec!["diff", "--ext-diff"],
            vec!["show", "--textconv"],
            vec!["grep", "-Ovim", "fn"],
            vec!["grep", "--open-files-in-pager=vim", "fn"],
            vec!["diff", "-O/tmp/order"],
            vec!["diff", &out, "src/a.rs"],
            vec!["diff", "--", &out, "src/a.rs"],
            vec!["diff", "../secret-key", "src/a.rs"],
        ];
        for args in cases {
            let o = git_call(&w, &args);
            assert!(
                o.is_error && o.content.starts_with("not run:"),
                "{args:?}: {o:?}"
            );
            assert!(!o.content.contains("s3"), "{args:?}: {o:?}");
        }
        assert!(!w.root.join("o.txt").exists());
        let o = w.run("git", &json!({"args": "diff", "full_output": null}));
        assert!(o.is_error && o.content.contains("args"), "{o:?}");
        // A pathspec after `--` that looks like an option is still a path.
        let o = git_call(&w, &["log", "--oneline", "--", "src/a.rs"]);
        assert!(!o.is_error, "{o:?}");
    }

    #[test]
    fn the_git_tool_is_only_for_read_only_sessions() {
        let (_dir, w) = ws(false);
        let o = git_call(&w, &["status"]);
        assert!(o.is_error && o.content.contains("unknown tool"), "{o:?}");
    }

    #[test]
    fn the_read_only_profile_writes_only_temporary_dirs() {
        let p = profile(&[PathBuf::from("/w")], true, &[]);
        assert!(!p.contains(".cargo"), "{p}");
        assert!(p.contains("(subpath \"/private/tmp\")"), "{p}");
        assert!(
            p.ends_with("(deny file-write* (subpath \"/w\"))\n"),
            "the root is denied last: {p}"
        );
        let p = profile(&[PathBuf::from("/w"), PathBuf::from("/g")], false, &[]);
        assert!(
            p.contains("(subpath \"/w\")")
                && p.contains("(subpath \"/g\")")
                && p.contains(".cargo"),
            "{p}"
        );
        assert!(!p.contains("(deny file-write* (subpath"), "{p}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn read_only_bash_cannot_write_the_root() {
        let probe = Command::new("/usr/bin/sandbox-exec")
            .args(["-p", "(version 1)(allow default)", "true"])
            .output();
        if !matches!(probe, Ok(ref o) if o.status.success()) {
            eprintln!("skipped: /usr/bin/sandbox-exec cannot run in a nested sandbox");
            return;
        }
        let (_dir, w) = ws(true);
        let w = w.with_access(true, &[]).unwrap();
        let o = w.run(
            "bash",
            &json!({"command": "cat src/a.rs && touch x", "timeout_secs": null, "full_output": null}),
        );
        assert!(o.content.contains("fn a()"), "reads work: {o:?}");
        assert!(
            o.exit_code != Some(0) && !w.root.join("x").exists(),
            "{o:?}"
        );
    }

    #[test]
    fn the_profile_denies_reading_keys_and_the_mcp_config() {
        let p = profile(&[PathBuf::from("/w")], false, &[PathBuf::from("/h/.dizzi")]);
        assert!(
            p.contains(
                r#"(deny file-read* file-write* (regex #"^/h/\.dizzi/([^/]*-key|mcp\.toml)$"))"#
            ),
            "{p}"
        );
    }

    #[test]
    fn long_output_keeps_the_end() {
        let t = tail(&"a".repeat(MAX_OUTPUT_CHARS + 5));
        assert!(t.starts_with("[... 5 characters cut]"));
    }
}
