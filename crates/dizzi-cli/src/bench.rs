//! `dizzi bench`: the ablation runner (D9, docs/bench.md). The effects
//! around dizzi-bench's pure rules: cloning, worktrees, running the suite
//! and the arms, and the files under `~/.dizzi/bench/`.
//!
//! The human's checkouts are never touched: each repository is cloned into
//! `bench/repos/<name>`, and every screen and run gets its own worktree of
//! that clone.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use dizzi_bench::record::{self, Arm, Outcome, RunRecord, Tokens};
use dizzi_bench::report;
use dizzi_bench::task::{self, Changed, Layout, Task};
use dizzi_loop::api::{parse_model, Provider};
use dizzi_loop::providers;

/// Lines of a failed suite or run kept in a record.
const DETAIL_LINES: usize = 15;
/// How long one suite run may take while screening or scoring.
const SUITE_TIMEOUT: Duration = Duration::from_secs(900);

pub struct Bench {
    pub root: PathBuf,
}

impl Bench {
    pub fn new(home: &Path) -> Bench {
        Bench {
            root: home.join("bench"),
        }
    }

    fn clone_dir(&self, repo: &str) -> PathBuf {
        self.root.join("repos").join(repo)
    }

    fn tasks_dir(&self, repo: &str) -> PathBuf {
        self.root.join("tasks").join(repo)
    }

    fn results(&self) -> PathBuf {
        self.root.join("results.jsonl")
    }
}

/// A finished process: exit code (`None` when killed), output, seconds.
struct Ran {
    code: Option<i32>,
    out: String,
    secs: f64,
    timed_out: bool,
}

/// Runs `cmd` in its own process group, killed as a group at `timeout`.
/// Removes the API credentials from `cmd`: only the `dizzi run` arms need
/// them. A suite cannot call the API with the human's key, and Claude Code
/// runs on the subscription, as documented, not billed outside the budget.
fn without_api_key(cmd: &mut Command) -> &mut Command {
    for k in dizzi_loop::tools::HIDDEN_ENV {
        cmd.env_remove(k);
    }
    cmd
}

fn run_cmd(mut cmd: Command, timeout: Duration) -> Result<Ran> {
    cmd.env_remove("VIRTUAL_ENV")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let started = Instant::now();
    let mut child = cmd.spawn().context("start the command")?;
    let pgid = child.id();
    let mut so = child.stdout.take().expect("piped stdout");
    let mut se = child.stderr.take().expect("piped stderr");
    let ro = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = so.read_to_end(&mut b);
        b
    });
    let re = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = se.read_to_end(&mut b);
        b
    });
    let mut timed_out = false;
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break Some(s);
        }
        if started.elapsed() >= timeout {
            timed_out = true;
            let _ = Command::new("kill")
                .args(["-KILL", &format!("-{pgid}")])
                .status();
            let _ = child.wait();
            break None;
        }
        thread::sleep(Duration::from_millis(200));
    };
    let mut out = String::from_utf8_lossy(&ro.join().unwrap_or_default()).into_owned();
    let err = String::from_utf8_lossy(&re.join().unwrap_or_default()).into_owned();
    if !err.is_empty() {
        out.push_str("\n--- stderr ---\n");
        out.push_str(&err);
    }
    Ok(Ran {
        code: status.and_then(|s| s.code()),
        out,
        secs: started.elapsed().as_secs_f64(),
        timed_out,
    })
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let o = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .with_context(|| format!("git {args:?}"))?;
    if !o.status.success() {
        bail!(
            "git {} failed in {}: {}",
            args.join(" "),
            dir.display(),
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

fn suite(dir: &Path, test_cmd: &str) -> Result<Ran> {
    let mut c = Command::new("/bin/sh");
    // The suite runs in the repository's own environment, not the one
    // `dizzi bench` happened to start in.
    c.args(["-c", test_cmd])
        .current_dir(dir)
        .env_remove("VIRTUAL_ENV");
    without_api_key(&mut c);
    run_cmd(c, SUITE_TIMEOUT)
}

fn last_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.trim_end().lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A worktree of the clone at the task's start: the parent commit with the
/// commit's tests put back, committed as `bench-start` so changes can be
/// diffed against it. Removed on drop.
struct Workspace {
    clone: PathBuf,
    dir: PathBuf,
}

impl Workspace {
    fn start(clone: &Path, dir: &Path, t: &Task) -> Result<Workspace> {
        if dir.exists() {
            let _ = git(
                clone,
                &["worktree", "remove", "--force", &dir.display().to_string()],
            );
            let _ = fs::remove_dir_all(dir);
        }
        if let Some(p) = dir.parent() {
            fs::create_dir_all(p)?;
        }
        git(
            clone,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                &dir.display().to_string(),
                &t.base,
            ],
        )?;
        let w = Workspace {
            clone: clone.to_path_buf(),
            dir: dir.to_path_buf(),
        };
        let mut args = vec!["checkout", t.commit.as_str(), "--"];
        args.extend(t.test_files.iter().map(String::as_str));
        git(dir, &args)?;
        for d in &t.deleted_tests {
            if dir.join(d).exists() {
                git(dir, &["rm", "-q", "--", d])?;
            }
        }
        git(dir, &["add", "-A"])?;
        let ident = [
            "-c",
            "user.name=dizzi-bench",
            "-c",
            "user.email=bench@dizzi.invalid",
        ];
        let mut commit = ident.to_vec();
        commit.extend([
            "commit",
            "-q",
            "--allow-empty",
            "--no-verify",
            "-m",
            "bench-start",
        ]);
        git(dir, &commit)?;
        Ok(w)
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = git(
            &self.clone,
            &[
                "worktree",
                "remove",
                "--force",
                &self.dir.display().to_string(),
            ],
        );
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub struct MineArgs {
    pub source: PathBuf,
    pub name: Option<String>,
    pub layout: Layout,
    pub test_cmd: String,
    pub max_tasks: usize,
}

/// Clones (or fetches) the repository, then walks its history newest first,
/// keeping commits that make tasks and screen clean: the suite fails at the
/// start and passes at the commit, twice.
pub fn mine(b: &Bench, a: &MineArgs) -> Result<()> {
    let source = fs::canonicalize(&a.source).with_context(|| format!("{}", a.source.display()))?;
    let name = a.name.clone().unwrap_or_else(|| {
        source
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "repo".into())
    });
    let name = record::safe_component(&name)
        .map_err(|e| anyhow!("{e}"))?
        .to_string();
    let clone = b.clone_dir(&name);
    if clone.exists() {
        git(&clone, &["fetch", "-q", "origin"])?;
    } else {
        fs::create_dir_all(clone.parent().expect("repos dir"))?;
        git(
            &b.root,
            &[
                "clone",
                "-q",
                &source.display().to_string(),
                &clone.display().to_string(),
            ],
        )?;
    }
    let tasks_dir = b.tasks_dir(&name);
    fs::create_dir_all(&tasks_dir)?;
    let rejected_path = b.root.join("rejected").join(format!("{name}.jsonl"));
    fs::create_dir_all(rejected_path.parent().expect("rejected dir"))?;
    let rejected: HashSet<String> = fs::read_to_string(&rejected_path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|v| v["commit"].as_str().map(str::to_string))
        .collect();
    let reject = |commit: &str, why: &str| -> Result<()> {
        eprintln!("  skip {}: {why}", &commit[..10]);
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&rejected_path)?;
        writeln!(f, "{}", serde_json::json!({"commit": commit, "why": why}))?;
        Ok(())
    };
    let mut kept = fs::read_dir(&tasks_dir)?.count();
    let commits = git(&clone, &["rev-list", "--no-merges", "origin/HEAD"])?;
    for commit in commits.lines() {
        if kept >= a.max_tasks {
            break;
        }
        let id = format!("{name}-{}", &commit[..7]);
        if tasks_dir.join(format!("{id}.json")).exists() || rejected.contains(commit) {
            continue;
        }
        let Ok(base) = git(&clone, &["rev-parse", &format!("{commit}^")]) else {
            reject(commit, "the first commit")?;
            continue;
        };
        let base = base.trim().to_string();
        let changed = changed(&clone, &base, commit)?;
        let sel = match task::select(&changed, &a.layout) {
            Ok(s) => s,
            Err(why) => {
                reject(commit, &why)?;
                continue;
            }
        };
        let message = git(&clone, &["log", "-1", "--format=%B", commit])?;
        let t = Task {
            id: id.clone(),
            repo: name.clone(),
            commit: commit.to_string(),
            base,
            intent: task::intent(&message),
            test_files: sel.test_files,
            deleted_tests: sel.deleted_tests,
            code_files: sel.code_files,
            code_lines: sel.code_lines,
            test_cmd: a.test_cmd.clone(),
        };
        eprintln!(
            "screening {id} ({} lines of code): {}",
            t.code_lines,
            t.intent.lines().next().unwrap_or("")
        );
        match screen(b, &clone, &t) {
            Ok(()) => {
                fs::write(
                    tasks_dir.join(format!("{id}.json")),
                    serde_json::to_string_pretty(&t)?,
                )?;
                kept += 1;
                eprintln!("  kept {id} ({kept} of {})", a.max_tasks);
            }
            Err(why) => reject(commit, &format!("{why:#}"))?,
        }
    }
    eprintln!("{kept} tasks in {}", tasks_dir.display());
    Ok(())
}

fn changed(clone: &Path, base: &str, commit: &str) -> Result<Vec<Changed>> {
    let status = git(clone, &["diff", "--name-status", "-M", base, commit])?;
    let numstat = git(clone, &["diff", "--numstat", "-M", base, commit])?;
    let lines: Vec<u32> = numstat
        .lines()
        .map(|l| {
            let mut p = l.split('\t');
            let a = p.next().and_then(|n| n.parse::<u32>().ok()).unwrap_or(0);
            let d = p.next().and_then(|n| n.parse::<u32>().ok()).unwrap_or(0);
            a + d
        })
        .collect();
    Ok(status
        .lines()
        .zip(lines.into_iter().chain(std::iter::repeat(0)))
        .filter_map(|(l, n)| {
            let parts: Vec<&str> = l.split('\t').collect();
            let st = parts.first()?.chars().next()?;
            Some(Changed {
                path: parts.last()?.to_string(),
                status: st,
                lines: n,
            })
        })
        .collect())
}

/// The suite must fail at the task's start and pass at the commit twice.
fn screen(b: &Bench, clone: &Path, t: &Task) -> Result<()> {
    let task_id = record::safe_component(&t.id).map_err(|e| anyhow!("{e}"))?;
    let dir = b.root.join("work").join(format!("screen-{task_id}"));
    let w = Workspace::start(clone, &dir, t)?;
    let before = suite(&w.dir, &t.test_cmd)?;
    if before.timed_out {
        bail!("the suite timed out at the start");
    }
    if before.code == Some(0) {
        bail!("the tests already pass before the change");
    }
    git(&w.dir, &["checkout", "-q", "-f", "--detach", &t.commit])?;
    for i in 1..=2 {
        let after = suite(&w.dir, &t.test_cmd)?;
        if after.code != Some(0) {
            bail!(
                "the suite does not pass at the commit (run {i}): {}",
                last_lines(&after.out, 3).replace('\n', " | ")
            );
        }
    }
    Ok(())
}

pub fn load_tasks(b: &Bench, repo: Option<&str>) -> Result<Vec<Task>> {
    let dir = b.root.join("tasks");
    let mut tasks = Vec::new();
    let Ok(repos) = fs::read_dir(&dir) else {
        return Ok(tasks);
    };
    for r in repos {
        let r = r?.path();
        if repo.is_some_and(|n| r.file_name().is_some_and(|f| f != n)) {
            continue;
        }
        for f in fs::read_dir(&r)? {
            let f = f?.path();
            let text = fs::read_to_string(&f)?;
            tasks.push(
                serde_json::from_str::<Task>(&text).with_context(|| format!("{}", f.display()))?,
            );
        }
    }
    tasks.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(tasks)
}

pub fn load_results(b: &Bench) -> Result<Vec<RunRecord>> {
    let Ok(text) = fs::read_to_string(b.results()) else {
        return Ok(Vec::new());
    };
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .enumerate()
        .map(|(i, l)| {
            serde_json::from_str(l).with_context(|| format!("results.jsonl line {}", i + 1))
        })
        .collect()
}

pub struct RunArgs {
    pub repo: Option<String>,
    pub tasks: Vec<String>,
    pub arms: Vec<Arm>,
    pub repeats: u32,
    pub jobs: usize,
    pub max_cost: f64,
    pub timeout: Duration,
    pub dizzi_bin: PathBuf,
    pub claude_bin: String,
    pub model: String,
    /// List prices for Chat Completions models, which dizzi's built-in
    /// Anthropic table does not cover; filled from the provider's entry.
    pub prices: BTreeMap<String, record::Price>,
    /// What a Chat Completions model needs in each run's fresh home.
    pub chat: Option<ChatSeed>,
    /// Pass `--no-sandbox` to the dizzi run arms (required off macOS).
    pub no_sandbox: bool,
}

struct Shared {
    queue: Vec<(Task, Arm, u32)>,
    spent: f64,
    /// API runs started and not yet finished, and finished.
    in_flight: u32,
    api_done: u32,
    stopped: bool,
}

impl RunArgs {
    fn provider_name(&self) -> String {
        parse_model(&self.model)
            .map(|(p, _)| p.name().to_string())
            .unwrap_or_default()
    }
}

/// What a Chat Completions model needs in each run's fresh home, taken from
/// the real home: the host's entry and its key.
pub struct ChatSeed {
    name: String,
    /// The `[name]` table as TOML, prices included.
    config_toml: String,
    /// Saved to `<name>-key` in the run home when the host needs one.
    key: Option<String>,
}

/// Checks a non-Anthropic model before the first run starts, so a bench
/// fails at the start instead of per run, and collects what each run's
/// fresh home must hold (`a.chat`, from the real home, whose entry a fresh
/// home would otherwise miss), and the model's list prices for the budget
/// (`a.prices`).
///
/// Also checks the host answers, and, off the built-in ollama (whose model
/// list holds only local pulls, not cloud models), that it serves the model.
fn check_model(a: &mut RunArgs) -> Result<()> {
    let (provider, model) = parse_model(&a.model)?;
    let Provider::Chat(name) = provider else {
        return Ok(());
    };
    let home = dizzi_contracts::paths::dizzi_home()?;
    let c = providers::load(&home, &name).map_err(|e| anyhow!("{e}"))?;
    a.prices = c
        .prices
        .iter()
        .map(|(m, p)| {
            (
                m.clone(),
                record::Price {
                    input: p.input,
                    output: p.output,
                    cache_read: p.cache_read,
                },
            )
        })
        .collect();
    let home = dizzi_contracts::paths::dizzi_home()?;
    let c = providers::load(&home, &name).map_err(|e| anyhow!("{e}"))?;
    a.prices = c
        .prices
        .iter()
        .map(|(m, p)| {
            (
                m.clone(),
                record::Price {
                    input: p.input,
                    output: p.output,
                    cache_read: p.cache_read,
                },
            )
        })
        .collect();
    let q = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
    let mut toml = format!(
        "[{}]\nbase_url = {}\nreasoning_effort = {}\nfree = {}\n",
        name,
        q(&c.base_url),
        c.reasoning_effort,
        c.free
    );
    for (m, p) in &c.prices {
        // cache_read is optional in providers.toml: written only when set.
        toml.push_str(&format!(
            "[{name}.prices.{}]\ninput = {}\noutput = {}\n",
            q(m),
            p.input,
            p.output
        ));
        if let Some(r) = p.cache_read {
            toml.push_str(&format!("cache_read = {r}\n"));
        }
    }
    a.chat = Some(ChatSeed {
        name: name.to_string(),
        config_toml: toml,
        key: c.key.clone(),
    });
    // The host must answer, and, off the built-in ollama (whose model list
    // holds only local pulls, not its cloud models), it must serve the
    // model a cloud run will name.
    let target = dizzi_loop::setup::Target::custom(&name, &c.base_url);
    let models = providers::list_models(&target, c.key.as_deref()).map_err(|e| anyhow!("{e}"))?;
    if name != providers::OLLAMA && models.iter().all(|m| *m != model) {
        bail!(
            "{} does not serve {:?}: its models are {}",
            name,
            model,
            models
                .iter()
                .take(12)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(())
}

/// What an API run is expected to cost before any has finished.
const FIRST_RUN_ESTIMATE: f64 = 1.0;

impl Shared {
    /// Whether one more API run fits: what is spent, plus what the runs in
    /// flight and this one are expected to spend (the mean so far), stays
    /// within the budget. Runs in flight are reserved, so parallel workers
    /// cannot all start on the last dollars.
    fn fits(&self, max_cost: f64) -> bool {
        let estimate = if self.api_done > 0 {
            self.spent / f64::from(self.api_done)
        } else {
            FIRST_RUN_ESTIMATE
        };
        self.spent + f64::from(self.in_flight + 1) * estimate <= max_cost
    }
}

/// Runs every (task, arm, repeat, model) not yet in `results.jsonl`, repeats
/// outermost so a budget stop leaves the arms balanced.
pub fn run(b: &Bench, a: RunArgs) -> Result<()> {
    let mut a = a;
    // The model names directories under the bench root before any task is
    // loaded or any run starts, so a value with a path in it is refused
    // here, not after runs may have already gone out.
    record::safe_component(&a.model).map_err(|e| anyhow!("{e}"))?;
    let mut tasks = load_tasks(b, a.repo.as_deref())?;
    if !a.tasks.is_empty() {
        tasks.retain(|t| a.tasks.contains(&t.id));
    }
    if tasks.is_empty() {
        bail!("no tasks: run `dizzi bench mine` first");
    }
    let api_arms = a.arms.iter().any(|x| x.dizzi_flags().is_some());
    let anthropic = parse_model(&a.model)?.0 == Provider::Anthropic;
    if api_arms
        && anthropic
        && std::env::var("ANTHROPIC_API_KEY").map_or(true, |k| k.trim().is_empty())
    {
        bail!("ANTHROPIC_API_KEY is not set: the dizzi run arms call the Messages API");
    }
    if api_arms && !anthropic {
        // The budget is the only cap on cost, so the exact model this
        // sweep names must have a list price, or it is refused at the
        // start, never recorded as free mid-run.
        check_model(&mut a).map_err(|e| {
            anyhow!(
                "the model {:?} cannot be billed for the bench budget: {e}\n\
                 add an [{}] table with a prices entry for it to ~/.dizzi/{}, \
                 or run with --max-cost 0 to run without a budget (every run then \
                 starts unsupervised)",
                a.model,
                a.provider_name(),
                providers::FILE
            )
        })?;
        let (_, name) = parse_model(&a.model)?;
        if dizzi_bench::record::cost_usd(&Tokens::default(), &name, &a.prices).is_none() {
            bail!(
                "the model {:?} has no list price for the bench budget: add a prices entry keyed \
                 {:?} to [{}] in ~/.dizzi/{}, or run with --max-cost 0 to run without a budget \
                 (every run then starts unsupervised)",
                a.model,
                name,
                a.provider_name(),
                providers::FILE
            );
        }
    }
    let done: HashSet<(String, Arm, u32, String)> = load_results(b)?
        .into_iter()
        .map(|r| (r.task, r.arm, r.rep, r.model))
        .collect();
    let mut queue = Vec::new();
    for rep in 0..a.repeats {
        for t in &tasks {
            for arm in &a.arms {
                if !done.contains(&(t.id.clone(), *arm, rep, a.model.clone())) {
                    queue.push((t.clone(), *arm, rep));
                }
            }
        }
    }
    queue.reverse();
    eprintln!(
        "{} runs to do ({} tasks, arms {}, {} repeats), {} at a time, budget ${:.2} for the API arms",
        queue.len(),
        tasks.len(),
        a.arms.iter().map(|x| x.as_str()).collect::<Vec<_>>().join(","),
        a.repeats,
        a.jobs,
        a.max_cost
    );
    let shared = Arc::new(Mutex::new(Shared {
        queue,
        spent: 0.0,
        in_flight: 0,
        api_done: 0,
        stopped: false,
    }));
    let results = Arc::new(Mutex::new(()));
    let args = Arc::new(a);
    let workers: Vec<_> = (0..args.jobs.max(1))
        .map(|_| {
            let (shared, results, args) = (shared.clone(), results.clone(), args.clone());
            let root = b.root.clone();
            thread::spawn(move || -> Result<()> {
                let b = Bench { root };
                loop {
                    let next = {
                        let mut s = shared.lock().expect("bench queue");
                        if s.stopped {
                            None
                        } else if s
                            .queue
                            .last()
                            .is_some_and(|(_, arm, _)| arm.dizzi_flags().is_some())
                            && !s.fits(args.max_cost)
                        {
                            if !s.queue.is_empty() {
                                eprintln!(
                                    "budget reached (${:.2}); stopping with {} runs left",
                                    s.spent,
                                    s.queue.len()
                                );
                            }
                            s.stopped = true;
                            None
                        } else {
                            let next = s.queue.pop();
                            if next
                                .as_ref()
                                .is_some_and(|(_, arm, _)| arm.dizzi_flags().is_some())
                            {
                                s.in_flight += 1;
                            }
                            next
                        }
                    };
                    let Some((t, arm, rep)) = next else {
                        return Ok(());
                    };
                    let r = run_one(&b, &args, &t, arm, rep).unwrap_or_else(|e| RunRecord {
                        task: t.id.clone(),
                        arm,
                        rep,
                        outcome: Outcome::Error,
                        model: args.model.clone(),
                        cost_usd: None,
                        requests: 0,
                        usage: Tokens::default(),
                        tool_raw: None,
                        tool_admitted: None,
                        wall_secs: 0.0,
                        detail: format!("{e:#}"),
                        at: now(),
                    });
                    eprintln!(
                        "{} {} #{}: {:?} in {:.0}s{}{}",
                        r.task,
                        r.arm.as_str(),
                        r.rep,
                        r.outcome,
                        r.wall_secs,
                        r.cost_usd.map_or(String::new(), |c| format!(", ${c:.2}")),
                        if r.outcome == Outcome::Error {
                            format!(": {}", r.detail.lines().next().unwrap_or(""))
                        } else {
                            String::new()
                        }
                    );
                    if arm.dizzi_flags().is_some() {
                        let mut s = shared.lock().expect("bench queue");
                        s.in_flight -= 1;
                        s.api_done += 1;
                        // A run that billed requests but whose cost cannot
                        // be read must not read as free: stop the sweep
                        // rather than keep launching runs a budget can no
                        // longer cover. A run that made no requests (an
                        // error before the first call) owes nothing.
                        let unbilled = r.requests == 0 && r.usage == Tokens::default();
                        if r.cost_usd.is_none() && !unbilled {
                            s.stopped = true;
                            eprintln!(
                                "{} {} #{}: its cost could not be read from the transcript; \
                                 stopping the sweep, {} runs left unstarted",
                                r.task,
                                r.arm.as_str(),
                                r.rep,
                                s.queue.len()
                            );
                        } else {
                            s.spent += r.cost_usd.unwrap_or(0.0);
                        }
                    }
                    let _guard = results.lock().expect("results lock");
                    let mut f = OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(b.results())?;
                    writeln!(f, "{}", serde_json::to_string(&r)?)?;
                }
            })
        })
        .collect();
    for w in workers {
        w.join().map_err(|_| anyhow!("a bench worker panicked"))??;
    }
    let s = shared.lock().expect("bench queue");
    eprintln!("API arms spent ${:.2} in this run", s.spent);
    Ok(())
}

fn run_one(b: &Bench, a: &RunArgs, t: &Task, arm: Arm, rep: u32) -> Result<RunRecord> {
    // Every name here is user input (a model, a repo, a task id): one with
    // a separator or `..` would send `remove_dir_all` outside the bench
    // root, so each is checked before it names a directory.
    let model = record::safe_component(&a.model).map_err(|e| anyhow!("{e}"))?;
    let repo = record::safe_component(&t.repo).map_err(|e| anyhow!("{e}"))?;
    let task_id = record::safe_component(&t.id).map_err(|e| anyhow!("{e}"))?;
    let name = format!("{}-{}-{rep}", task_id, arm.as_str());
    let out_dir = b.root.join("runs").join(format!("{}-{name}", model));
    if out_dir.exists() {
        fs::remove_dir_all(&out_dir)?;
    }
    fs::create_dir_all(&out_dir)?;
    let w = Workspace::start(&b.clone_dir(repo), &b.root.join("work").join(&name), t)?;
    let prompt = task::prompt(t);
    let mut rec = RunRecord {
        task: t.id.clone(),
        arm,
        rep,
        outcome: Outcome::Failed,
        model: a.model.clone(),
        cost_usd: None,
        requests: 0,
        usage: Tokens::default(),
        tool_raw: None,
        tool_admitted: None,
        wall_secs: 0.0,
        detail: String::new(),
        at: now(),
    };
    let ran = match arm.dizzi_flags() {
        Some(flags) => {
            let home = out_dir.join("home");
            fs::create_dir_all(&home)?;
            if let Some(chat) = &a.chat {
                let chat_name = record::safe_component(&chat.name).map_err(|e| anyhow!("{e}"))?;
                fs::write(home.join(providers::FILE), &chat.config_toml)?;
                if let Some(k) = &chat.key {
                    // A credential in a run directory: only its owner may
                    // read it, as providers.rs writes the real one.
                    use std::os::unix::fs::OpenOptionsExt;
                    let path = home.join(format!("{}-key", chat_name));
                    let mut f = OpenOptions::new()
                        .write(true)
                        .create(true)
                        .truncate(true)
                        .mode(0o600)
                        .open(&path)?;
                    f.write_all(format!("{k}\n").as_bytes())?;
                    f.flush()?;
                }
            }
            let mut c = Command::new(&a.dizzi_bin);
            c.args(["run", "-p", &prompt, "--model", &a.model])
                .args(flags)
                .args(a.no_sandbox.then_some("--no-sandbox"))
                .current_dir(&w.dir)
                .env("DIZZI_HOME", &home)
                .env_remove("DIZZI_HOOKS");
            let ran = run_cmd(c, a.timeout)?;
            let transcripts: Vec<PathBuf> = fs::read_dir(home.join("sessions"))
                .map(|d| {
                    d.filter_map(|e| e.ok().map(|e| e.path()))
                        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
                        .collect()
                })
                .unwrap_or_default();
            // A fresh home holds exactly this run's session. Anything else
            // is an error: a run with no transcript must not read as free.
            if transcripts.len() != 1 && !ran.timed_out {
                rec.outcome = Outcome::Error;
                rec.detail = format!(
                    "expected one transcript in {}, found {}: {}",
                    home.join("sessions").display(),
                    transcripts.len(),
                    last_lines(&ran.out, DETAIL_LINES)
                );
            }
            if let Some(tp) = transcripts.first() {
                let m = record::transcript_metrics(&fs::read_to_string(tp)?)
                    .map_err(|e| anyhow!("{}: {e}", tp.display()))?;
                rec.requests = m.requests;
                rec.usage = m.usage;
                rec.tool_raw = Some(m.tool_raw);
                rec.tool_admitted = Some(m.tool_admitted);
                // The dedupe keys on what this sweep asked for (a.model),
                // not the host's shorter name for it. Prices are keyed by
                // the provider's own model name, without its prefix.
                let (_, pricing_model) = parse_model(&rec.model)?;
                rec.cost_usd = dizzi_bench::record::cost_usd(&rec.usage, &pricing_model, &a.prices);
            }
            if !ran.timed_out && !matches!(ran.code, Some(0) | Some(3)) {
                rec.outcome = Outcome::Error;
                rec.detail = format!(
                    "dizzi run exited {:?}: {}",
                    ran.code,
                    last_lines(&ran.out, DETAIL_LINES)
                );
            }
            ran
        }
        None => {
            let mut c = Command::new(&a.claude_bin);
            c.args([
                "-p",
                &prompt,
                "--output-format",
                "json",
                "--model",
                &a.model,
                "--effort",
                "high",
                "--permission-mode",
                "acceptEdits",
                "--allowedTools",
                "Bash,Read,Edit,Write,Glob,Grep",
                "--no-session-persistence",
            ])
            .current_dir(&w.dir)
            .env("DIZZI_HOOKS", "off");
            without_api_key(&mut c);
            let ran = run_cmd(c, a.timeout)?;
            if !ran.timed_out {
                match record::claude_metrics(
                    ran.out.split("\n--- stderr ---\n").next().unwrap_or(""),
                ) {
                    Ok(m) => {
                        rec.cost_usd = m.cost_usd;
                        rec.requests = m.turns;
                        rec.usage = m.usage;
                        // Stopped by an error (a usage limit, an API error):
                        // the arm did not run the task, so it is not scored.
                        if m.is_error {
                            rec.outcome = Outcome::Error;
                            rec.detail = format!("claude ended with an error: {}", m.result);
                        }
                    }
                    Err(e) => {
                        rec.outcome = Outcome::Error;
                        rec.detail = format!("{e}: {}", last_lines(&ran.out, DETAIL_LINES));
                    }
                }
            }
            ran
        }
    };
    rec.wall_secs = ran.secs;
    fs::write(out_dir.join("agent.log"), &ran.out)?;
    if ran.timed_out {
        rec.outcome = Outcome::Timeout;
    }
    // What the agent changed, against the task's start.
    git(&w.dir, &["add", "-A"])?;
    let diff = git(&w.dir, &["diff", "--cached", "--binary", "HEAD"])?;
    fs::write(out_dir.join("changes.diff"), &diff)?;
    if rec.outcome == Outcome::Error {
        return Ok(rec);
    }
    let touched = git(&w.dir, &["diff", "--cached", "--name-status", "HEAD"])?;
    let tampered: Vec<&str> = touched
        .lines()
        .filter(|l| !l.starts_with('A'))
        .filter_map(|l| l.split('\t').nth(1))
        .filter(|p| t.test_files.iter().any(|f| f == p) || under_tests(p, t))
        .collect();
    if !tampered.is_empty() && rec.outcome != Outcome::Timeout {
        rec.outcome = Outcome::Tampered;
        rec.detail = format!("changed test files: {}", tampered.join(", "));
        return Ok(rec);
    }
    if rec.outcome == Outcome::Timeout {
        rec.detail = format!("stopped after {}s", a.timeout.as_secs());
        return Ok(rec);
    }
    let s = suite(&w.dir, &t.test_cmd)?;
    fs::write(out_dir.join("suite.log"), &s.out)?;
    if s.timed_out {
        // The suite, not the agent, ran out of time: not a task failure.
        rec.outcome = Outcome::Error;
        rec.detail = format!(
            "the suite timed out while scoring, after {}s",
            SUITE_TIMEOUT.as_secs()
        );
        return Ok(rec);
    }
    if s.code == Some(0) {
        rec.outcome = Outcome::Solved;
    } else {
        rec.outcome = Outcome::Failed;
        let why = last_lines(&s.out, DETAIL_LINES);
        rec.detail = if rec.detail.is_empty() {
            why
        } else {
            format!("{}\n{why}", rec.detail)
        };
    }
    Ok(rec)
}

/// A path in a directory that holds the task's tests: an existing test file
/// there must not change (a conftest that skips them is tampering too).
fn under_tests(path: &str, t: &Task) -> bool {
    t.test_files.iter().chain(&t.deleted_tests).any(|f| {
        let dir = Path::new(f).parent().unwrap_or(Path::new(""));
        let top = dir
            .components()
            .next()
            .map(|c| c.as_os_str().to_string_lossy().into_owned());
        top.is_some_and(|top| path.starts_with(&format!("{top}/")))
    })
}

pub fn report(b: &Bench) -> Result<String> {
    let rs = load_results(b)?;
    if rs.is_empty() {
        bail!("no results yet in {}", b.results().display());
    }
    Ok(report::render(&rs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_existing_file_in_the_tests_tree_counts_as_a_test_file() {
        let t = Task {
            id: "r-1".into(),
            repo: "r".into(),
            commit: "c".into(),
            base: "b".into(),
            intent: "x".into(),
            test_files: vec!["tests/unit/test_a.py".into()],
            deleted_tests: vec![],
            code_files: vec!["src/a.py".into()],
            code_lines: 3,
            test_cmd: "true".into(),
        };
        assert!(under_tests("tests/conftest.py", &t));
        assert!(under_tests("tests/unit/other.py", &t));
        assert!(!under_tests("src/a.py", &t));
    }

    #[test]
    fn the_budget_reserves_runs_in_flight() {
        let mut s = Shared {
            queue: vec![],
            spent: 0.0,
            in_flight: 0,
            api_done: 0,
            stopped: false,
        };
        // Before any run finishes, each is reserved at the first estimate.
        assert!(s.fits(3.0));
        s.in_flight = 2;
        assert!(s.fits(3.0));
        s.in_flight = 3;
        assert!(!s.fits(3.0), "a fourth run in flight would pass $3");
        // Then at the mean so far: $2 over 4 runs is $0.50 each.
        s.in_flight = 1;
        s.api_done = 4;
        s.spent = 2.0;
        assert!(s.fits(3.0));
        s.in_flight = 2;
        assert!(!s.fits(3.0));
    }

    #[test]
    fn a_command_past_its_time_is_killed_with_its_children() {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", "sleep 30 & sleep 30; echo never"]);
        let r = run_cmd(c, Duration::from_millis(500)).unwrap();
        assert!(
            r.timed_out && r.code.is_none() && r.secs < 5.0,
            "{}",
            r.secs
        );
        let mut ok = Command::new("/bin/sh");
        ok.args(["-c", "echo out; echo err >&2; exit 4"]);
        let r = run_cmd(ok, Duration::from_secs(5)).unwrap();
        assert_eq!(r.code, Some(4));
        assert!(
            r.out.contains("out") && r.out.contains("--- stderr ---\nerr"),
            "{}",
            r.out
        );
    }
}
