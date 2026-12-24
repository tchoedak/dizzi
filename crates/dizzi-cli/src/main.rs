//! `dizzi`: CliEntry, HookEntry and (later) McpToolEntry.

mod autostart;
mod bench;
mod editor;
mod episode_hooks;
mod eval;
mod eval_harness;
mod eval_memory;
mod eval_review;
mod failover_term;
mod failover_wizard;
mod focus;
mod guide;
mod guide_term;
mod gutter;
mod hook;
mod last;
mod later;
mod markdown;
mod mascot;
mod mcp;
mod prompt;
mod ps;
mod review_hook;
mod run;
mod theme;
mod transcript;
mod tty;
mod util;

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use dizzi_client::{ClientError, DaemonClient};
use dizzi_contracts::{
    paths, rpc, CloseIntention, CreateFeedbackResult, Episode, FeedbackAnchor, FeedbackNote,
    FeedbackSource, FeedbackStatus, GateReport, GateReportRequest, GetFeedback, Intention,
    IntentionReport, IntentionReportRequest, JudgeReport, JudgeRequest, ListEpisodes, ListFeedback,
    ListIntentions, ListMemories, Memory, MemoryRef, MemoryReport, MemoryReportRequest,
    NewFeedback, NewIntention, NewMemory, Pong, ReviewReport, ReviewReportRequest, SleepReport,
    SleepRequest, StatusUpdate,
};

use crate::episode_hooks::HookKind;

#[derive(Parser)]
#[command(
    name = "dizzi",
    version,
    about = "Dizzi coding agent harness; `dizzi` alone starts the REPL (`dizzi run`)"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Host hook entry points (wired into Claude Code settings).
    Hook {
        #[command(subcommand)]
        event: HookEvent,
    },
    /// Leave feedback on what the harness just did, or manage notes.
    Fb(FbArgs),
    /// Run dizzid, the per-user daemon, in the foreground.
    Daemon,
    /// Check whether dizzid is running.
    Status,
    /// Live dizzi sessions and the processes they started; `k` kills one.
    Ps,
    /// Recent episodes (recorded tool calls), newest first.
    Episodes {
        /// Only this session.
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// Dizzi's own agent loop (Phase 2 tracer bullet): a REPL in the
    /// current repo, or one prompt with -p. Calls the Messages API with
    /// ANTHROPIC_API_KEY, billed per token, or with --model provider:model
    /// OpenAI's Responses API (with an API key, or on a ChatGPT plan) or a
    /// Chat Completions host such as a local Ollama.
    Run {
        /// Run this one prompt, then exit.
        #[arg(short = 'p', long)]
        prompt: Option<String>,
        /// Continue a session: this id, or without one the newest session
        /// in this workspace. Its model, effort and max tokens carry over
        /// unless given; others given switch to them, as /model and
        /// /effort do.
        #[arg(long, num_args = 0..=1, default_missing_value = "", value_name = "SESSION")]
        resume: Option<String>,
        /// provider:model, or a bare Anthropic model name. Providers:
        /// anthropic, openai (key in ~/.dizzi/openai-key), chatgpt (a ChatGPT
        /// plan; sign in with `dizzi providers`), ollama, and Chat Completions
        /// hosts in ~/.dizzi/providers.toml. [default: claude-opus-5-5]
        #[arg(long)]
        model: Option<String>,
        /// low, medium, high, xhigh or max. [default: high]
        #[arg(long)]
        effort: Option<dizzi_loop::api::Effort>,
        /// [default: 64000]
        #[arg(long)]
        max_tokens: Option<u32>,
        /// Run shell commands unconfined (required off macOS).
        #[arg(long)]
        no_sandbox: bool,
        /// Do not talk to dizzid: no episodes, gate, memory, intentions or review.
        #[arg(long)]
        no_daemon: bool,
        /// Skip the second-model review after each turn.
        #[arg(long)]
        no_review: bool,
        /// Do not send the workspace header before each request (the
        /// header's ablation).
        #[arg(long)]
        no_header: bool,
        /// Pass every tool output to the model whole (the output gate's
        /// ablation).
        #[arg(long)]
        no_gating: bool,
        /// Drop the steps the live box prunes instead of printing them into
        /// scrollback (the spill's ablation).
        #[arg(long)]
        no_spill: bool,
        /// How turns look at a terminal: `gutter` (the default) or
        /// `classic`, the live box (the gutter view's ablation). Without
        /// it, `DIZZI_UI`.
        #[arg(long, value_name = "VIEW")]
        ui: Option<String>,
        /// Nap when the context reaches this many tokens: the model writes a
        /// checkpoint and the conversation starts over from it.
        #[arg(long, value_name = "TOKENS", default_value_t = dizzi_loop::nap::DEFAULT_NAP_AT)]
        nap_at: u64,
        /// Never nap; a session that fills the context window fails (the
        /// nap's ablation).
        #[arg(long, conflicts_with = "nap_at")]
        no_nap: bool,
        /// Do not offer the server-side web tools (search and fetch). A
        /// session resumes with the tools it started with.
        #[arg(long)]
        no_web: bool,
        /// Do not connect to the MCP servers in ~/.dizzi/mcp.toml (MCP's
        /// ablation). Also disables /mcp in the session.
        #[arg(long)]
        no_mcp: bool,
        /// When the model's usage runs out, stop the turn instead of going
        /// on with the fallbacks in ~/.dizzi/failover.toml (failover's
        /// ablation; docs/failover.md).
        #[arg(long)]
        no_failover: bool,
        /// Do not fill the /model and /resume menus from the providers and
        /// the sessions (the completion pools' ablation): the commands and
        /// their static arguments (/effort, /theme) still complete.
        #[arg(long)]
        no_complete: bool,
        /// Print each turn as plain lines even at a terminal, instead of
        /// the live box that collapses to one line when the turn ends.
        #[arg(long)]
        plain: bool,
        /// The color theme: ink (the default, for a dark terminal),
        /// nightlight (dark) or daybreak (light). Without it, DIZZI_THEME,
        /// else the last one used.
        #[arg(long, value_name = "NAME")]
        theme: Option<String>,
        /// Change nothing: no write or edit tools and no MCP. Shell commands
        /// write only temporary directories; with --no-sandbox there is no
        /// shell, and a read-only git tool reads instead.
        #[arg(long)]
        read_only: bool,
        /// A directory beyond the workspace the file tools may use; writable
        /// unless --read-only. Repeatable.
        #[arg(long, value_name = "DIR")]
        add_dir: Vec<PathBuf>,
        /// Write the prompt's final answer to this file (with -p).
        #[arg(long, value_name = "FILE", requires = "prompt")]
        output: Option<PathBuf>,
        /// Leave no session behind (with -p): the transcript is not kept
        /// and the last-used model, effort and theme are not changed.
        #[arg(long, requires = "prompt", conflicts_with = "resume")]
        ephemeral: bool,
    },
    /// Set up model providers: Anthropic, OpenAI, Ollama, or any
    /// OpenAI-compatible host. Each key is checked before it is saved. The
    /// same guide `/providers` opens in a session.
    Providers,
    /// The ablation runner (D9, docs/bench.md): tasks from git history, run
    /// by each arm, compared.
    Bench {
        #[command(subcommand)]
        action: BenchCmd,
    },
    /// MCP servers for `dizzi run`: absorb them from Claude Code and Codex,
    /// list, check, and sign in.
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },
    /// Intentions: things to do later in this repo, on a cue.
    Later {
        #[command(subcommand)]
        action: LaterAction,
    },
    /// Place-indexed memories: add by hand, list, show, reject.
    Memory {
        #[command(subcommand)]
        action: MemoryAction,
    },
    /// Consolidate recent sessions into memories now (dizzid also does
    /// this on its own when idle). Prints the memory diff.
    Sleep {
        /// Look back this many days instead of since the last run.
        #[arg(long)]
        days: Option<u32>,
        /// Run the model and the checks, write nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Offline evaluations over local session transcripts.
    Eval {
        #[command(subcommand)]
        what: EvalWhat,
    },
}

#[derive(Subcommand)]
enum EvalWhat {
    /// Baseline for the evidence gate: how often turns end after code edits
    /// with no passing check and no admission that the change is unverified.
    FalseDone {
        /// Transcript roots (default: Claude Code's projects directory).
        dirs: Vec<PathBuf>,
        /// Print N turns with edits (location, class, excerpt) for
        /// hand-labeling, stratified across the rule's classes and projects.
        #[arg(long, default_value_t = 0)]
        sample: usize,
        /// Also write the sample as a label sheet (JSON lines) to this path.
        /// It holds local paths: keep it outside any repo.
        #[arg(long, requires = "sample")]
        sheet: Option<PathBuf>,
        /// Score a filled label sheet against the rule.
        #[arg(long, conflicts_with = "sheet")]
        labels: Option<PathBuf>,
        /// Projects to list, by number of turns with edits.
        #[arg(long, default_value_t = 15)]
        top: usize,
    },
    /// How the evidence gate behaved live: blocks, what blocked turns did
    /// next, prediction accuracy and loop length. Reads dizzid's records.
    Gate {
        /// Look back this many days.
        #[arg(long, default_value_t = 14)]
        days: u32,
    },
    /// Whether surfacing memories changes turns: the withheld comparison,
    /// precision, recall checks, the store and the seeded-recall fixture.
    /// Reads dizzid's records.
    Memory {
        /// Look back this many days.
        #[arg(long, default_value_t = 14)]
        days: u32,
    },
    /// Whether intentions get done: created, fired and closed, per arm.
    /// Reads dizzid's records.
    Intentions {
        /// Look back this many days.
        #[arg(long, default_value_t = 14)]
        days: u32,
    },
    /// Whether second-model review changes turns: the reviewed and withheld
    /// arms, findings, wakes and review time. Reads dizzid's records.
    Review {
        /// Look back this many days.
        #[arg(long, default_value_t = 14)]
        days: u32,
    },
    /// dizzi run against Claude Code on the human's own sessions, in the
    /// workspaces where both ran: corrections, interrupts and cost. Reads
    /// the transcripts; no daemon needed.
    Harness {
        /// Look back this many days.
        #[arg(long, default_value_t = 30)]
        days: u32,
    },
}

#[derive(Subcommand)]
enum McpAction {
    /// Absorb MCP servers from Claude Code and Codex into ~/.dizzi/mcp.toml.
    /// Reads every ~/.claude* and ~/.codex* profile (and ~/.claude.json)
    /// unless --from is given. Never overwrites a server already there.
    Import {
        /// A profile directory (or a .claude.json) to read instead; repeat
        /// for more.
        #[arg(long)]
        from: Vec<PathBuf>,
        /// Show what would change; write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Only these servers.
        names: Vec<String>,
    },
    /// The configured servers. Header and env values are never shown.
    List,
    /// Connect to servers (all enabled ones, or these) and list their tools
    /// and what their definitions cost per request.
    Check { names: Vec<String> },
    /// Sign in to an HTTP server's authorization server in the browser.
    Login {
        name: String,
        /// Print the sign-in link instead of opening a browser.
        #[arg(long)]
        no_browser: bool,
    },
    /// Forget a server's login.
    Logout { name: String },
}

#[derive(Subcommand)]
enum LaterAction {
    /// Remember to do something in the current repo: at the next session
    /// (default), on a date, or when a place is touched. Never withheld.
    Add {
        /// Fire at the first session on or after this date (YYYY-MM-DD, UTC).
        #[arg(long, conflicts_with = "at")]
        on: Option<String>,
        /// Fire when a tool call walks into this place: `path:<glob>` or
        /// `cmd:<command prefix>`.
        #[arg(long)]
        at: Option<String>,
        /// What to do, at most 280 characters.
        text: Vec<String>,
    },
    /// Open intentions of the current repo (every repo with --all-repos;
    /// every state with --all).
    List {
        #[arg(long)]
        all_repos: bool,
        #[arg(long)]
        all: bool,
    },
    /// Mark an intention done.
    Done { id: String },
    /// Drop an intention that no longer applies.
    Drop {
        id: String,
        #[arg(long)]
        why: Option<String>,
    },
    /// Judge now whether fired intentions were done (dizzid also does it
    /// when idle, once a day).
    Judge {
        /// Show the verdicts without recording them.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum MemoryAction {
    /// Attach a memory to a place in the current repo. It surfaces when an
    /// agent reads, edits or runs something there.
    Add {
        /// `path:<repo-relative path or glob>` or `cmd:<command prefix>`,
        /// e.g. `path:src/store/*.rs` or `cmd:cargo test`.
        #[arg(long)]
        place: String,
        /// Only surface when the tool output matches this regex
        /// (case-insensitive), e.g. `database is locked`.
        #[arg(long)]
        cue: Option<String>,
        /// A check that the memory still holds: `exists:<path>`,
        /// `contains:<path>:<regex>` or `absent:<path>:<regex>`.
        #[arg(long)]
        verify: Option<String>,
        /// The memory, at most 280 characters.
        text: Vec<String>,
    },
    /// Memories of the current repo (or of every repo with --all-repos).
    List {
        #[arg(long)]
        all_repos: bool,
        /// Include rejected memories.
        #[arg(long)]
        rejected: bool,
    },
    /// One memory in full, with how often it was shown and withheld.
    Show { id: String },
    /// Veto a memory: it never surfaces again.
    Reject { id: String },
}

#[derive(Subcommand)]
enum HookEvent {
    /// Claude Code UserPromptSubmit: captures `fb: ...` prompts.
    PromptSubmit,
    /// Claude Code SessionStart: asks for predictions when enabled.
    SessionStart,
    /// Claude Code PostToolUse and PostToolUseFailure: records an episode.
    PostTool,
    /// Claude Code Stop: the evidence gate.
    Stop,
    /// Claude Code Stop, run with `asyncRewake`: the second-model review.
    Review,
}

#[derive(Args)]
#[command(args_conflicts_with_subcommands = true)]
struct FbArgs {
    #[command(subcommand)]
    action: Option<FbAction>,
    /// The feedback comment.
    comment: Vec<String>,
    /// Anchor to the last N turns of the session.
    #[arg(long, default_value_t = 1)]
    last: u32,
    /// Transcript to anchor to (default: newest Claude Code transcript for this directory).
    #[arg(long)]
    transcript: Option<PathBuf>,
    /// Do not anchor the note to any session events.
    #[arg(long)]
    no_anchor: bool,
}

#[derive(Subcommand)]
enum FbAction {
    /// List open notes (or all with --all).
    List {
        #[arg(long)]
        all: bool,
    },
    /// Show one note, including the fixer's reply.
    Show { id: String },
    /// Set a note's status (e.g. `new` to retry).
    Set {
        id: String,
        status: String,
        #[arg(long)]
        reply: Option<String>,
    },
}

fn main() -> ExitCode {
    // `dizzi` alone starts the REPL, as `dizzi run` does.
    let cli = if std::env::args_os().len() == 1 {
        Cli::parse_from(["dizzi", "run"])
    } else {
        Cli::parse()
    };
    let res = match cli.cmd {
        Cmd::Hook {
            event: HookEvent::PromptSubmit,
        } => run_prompt_submit(),
        Cmd::Hook {
            event: HookEvent::SessionStart,
        } => run_episode_hook(HookKind::SessionStart),
        Cmd::Hook {
            event: HookEvent::PostTool,
        } => run_episode_hook(HookKind::PostTool),
        Cmd::Hook {
            event: HookEvent::Stop,
        } => run_episode_hook(HookKind::Stop),
        Cmd::Hook {
            event: HookEvent::Review,
        } => run_review_hook(),
        Cmd::Fb(args) => run_fb(args),
        Cmd::Daemon => Ok(dizzid::entry::main(&dizzi_agent_ready)),
        Cmd::Status => run_status(),
        Cmd::Ps => run_ps(),
        Cmd::Providers => run_providers(),
        Cmd::Episodes { session, limit } => run_episodes(session, limit),
        Cmd::Memory { action } => run_memory(action),
        Cmd::Later { action } => run_later(action),
        Cmd::Mcp { action } => run_mcp(action),
        Cmd::Run {
            prompt,
            resume,
            model,
            effort,
            max_tokens,
            no_sandbox,
            no_daemon,
            no_review,
            no_header,
            no_gating,
            nap_at,
            no_nap,
            no_web,
            no_mcp,
            no_failover,
            no_complete,
            no_spill,
            ui,
            plain,
            theme,
            read_only,
            add_dir,
            output,
            ephemeral,
        } => run_agent(run::RunArgs {
            prompt,
            resume,
            model,
            effort,
            max_tokens,
            sandbox: !no_sandbox,
            daemon: !no_daemon,
            review: !no_review && !no_daemon,
            header: !no_header,
            gating: !no_gating,
            nap_at: (!no_nap).then_some(nap_at),
            web: !no_web,
            mcp: !no_mcp && !read_only,
            failover: !no_failover,
            complete: !no_complete,
            spill: !no_spill,
            ui,
            plain,
            theme,
            read_only,
            add_dirs: add_dir,
            output,
            ephemeral,
        }),
        Cmd::Bench { action } => run_bench(action),
        Cmd::Sleep { days, dry_run } => run_sleep(days, dry_run),
        Cmd::Eval {
            what:
                EvalWhat::FalseDone {
                    dirs,
                    sample,
                    sheet,
                    labels,
                    top,
                },
        } => run_eval_false_done(dirs, sample, sheet, labels, top),
        Cmd::Eval {
            what: EvalWhat::Gate { days },
        } => run_eval_gate(days),
        Cmd::Eval {
            what: EvalWhat::Memory { days },
        } => run_eval_memory(days),
        Cmd::Eval {
            what: EvalWhat::Review { days },
        } => run_eval_review(days),
        Cmd::Eval {
            what: EvalWhat::Intentions { days },
        } => run_eval_intentions(days),
        Cmd::Eval {
            what: EvalWhat::Harness { days },
        } => run_eval_harness(days),
    };
    match res {
        Ok(code) => code,
        Err(e) => {
            eprintln!("dizzi: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// A client for dizzid, started first if it is not running. A failed start
/// is said on stderr; the caller then meets an unreachable daemon, as it
/// would have without auto-start.
fn client() -> Result<DaemonClient> {
    let home = paths::dizzi_home()?;
    if let Err(e) = autostart::ensure(&home) {
        eprintln!("dizzi: {e:#}");
    }
    Ok(DaemonClient::new(paths::socket_path(&home)))
}

/// Set by dizzid in sessions it launches itself (sleep runs), so they
/// leave no episodes, get no memories and are never gated.
fn hooks_off() -> bool {
    std::env::var("DIZZI_HOOKS").as_deref() == Ok("off")
}

fn run_prompt_submit() -> Result<ExitCode> {
    // Read the whole payload even when off: a hook that exits unread
    // makes the host's write fail with a broken pipe.
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .context("read hook input")?;
    if hooks_off() {
        return Ok(ExitCode::SUCCESS);
    }
    let home = paths::dizzi_home()?;
    if let Some(out) = hook::prompt_submit(&input, &home, &client()?)? {
        println!("{out}");
    }
    Ok(ExitCode::SUCCESS)
}

/// Never fails the host session: problems are reported as a hook message.
fn run_episode_hook(kind: HookKind) -> Result<ExitCode> {
    // Read the whole payload even when off: a hook that exits unread
    // makes the host's write fail with a broken pipe.
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .context("read hook input")?;
    if hooks_off() {
        return Ok(ExitCode::SUCCESS);
    }
    let home = paths::dizzi_home()?;
    if let Some(out) = episode_hooks::handle(kind, &input, &home, &client()?) {
        println!("{out}");
    }
    Ok(ExitCode::SUCCESS)
}

fn run_review_hook() -> Result<ExitCode> {
    // Read the whole payload even when off (see run_episode_hook).
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .context("read hook input")?;
    if hooks_off() {
        return Ok(ExitCode::SUCCESS);
    }
    let (code, stderr) = review_hook::run(&input, &client()?.with_timeout(review_hook::WAIT));
    if let Some(msg) = stderr {
        eprintln!("{msg}");
    }
    Ok(ExitCode::from(code))
}

fn run_episodes(session: Option<String>, limit: u32) -> Result<ExitCode> {
    let eps: Vec<Episode> = client()?.call(
        rpc::EPISODE_LIST,
        &ListEpisodes {
            session_id: session,
            limit,
        },
    )?;
    if eps.is_empty() {
        println!("no episodes");
    }
    for e in eps {
        let summary: String = e.summary.chars().take(60).collect();
        let verdict = match (&e.verdict, &e.verdict_detail) {
            (Some(_), Some(d)) => format!("  [{d}]"),
            (Some(v), None) => format!("  [prediction {v}]"),
            _ => String::new(),
        };
        println!(
            "{:>6}  {:<8} {:<6} {:<11} {}{}",
            e.seq, e.tool, e.kind, e.outcome, summary, verdict
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn run_eval_false_done(
    mut dirs: Vec<PathBuf>,
    sample: usize,
    sheet: Option<PathBuf>,
    labels: Option<PathBuf>,
    top: usize,
) -> Result<ExitCode> {
    if dirs.is_empty() {
        dirs.push(transcript::claude_config_dir()?.join("projects"));
    }
    let report = eval::false_done(&dirs)?;
    eval::print(&report, top);
    let picked = eval::sample(&report.edit_turns, sample);
    eval::print_sample(&picked);
    if let Some(path) = sheet {
        eval::write_sheet(&path, &picked)?;
        println!("\nwrote {} turns to {}", picked.len(), path.display());
    }
    if let Some(path) = labels {
        let text =
            std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        println!();
        eval::print_score(&eval::score(&report, &text)?);
    }
    Ok(ExitCode::SUCCESS)
}

fn run_eval_gate(days: u32) -> Result<ExitCode> {
    let now = now_secs()?;
    let r: GateReport = client()?.call(
        rpc::GATE_REPORT,
        &GateReportRequest {
            since: now - i64::from(days) * 86_400,
        },
    )?;
    eval::print_gate(&r, days);
    Ok(ExitCode::SUCCESS)
}

fn run_eval_memory(days: u32) -> Result<ExitCode> {
    let r: MemoryReport = client()?.call(
        rpc::MEMORY_REPORT,
        &MemoryReportRequest {
            since: now_secs()? - i64::from(days) * 86_400,
        },
    )?;
    print!("{}", eval_memory::render(&r, days));
    Ok(ExitCode::SUCCESS)
}

fn run_eval_review(days: u32) -> Result<ExitCode> {
    let r: ReviewReport = client()?.call(
        rpc::REVIEW_REPORT,
        &ReviewReportRequest {
            since: now_secs()? - i64::from(days) * 86_400,
        },
    )?;
    print!("{}", eval_review::render(&r, days));
    Ok(ExitCode::SUCCESS)
}

/// Every `.jsonl` one level under `dir`'s subdirectories, or directly in it
/// with `flat`; nothing when `dir` does not exist.
fn jsonl_files(dir: &Path, flat: bool) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let read = |d: &Path| -> Result<Vec<PathBuf>> {
        match std::fs::read_dir(d) {
            Ok(e) => e
                .map(|e| Ok(e?.path()))
                .collect::<std::io::Result<Vec<_>>>()
                .with_context(|| format!("list {}", d.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e).with_context(|| format!("list {}", d.display())),
        }
    };
    let dirs = if flat {
        vec![dir.to_path_buf()]
    } else {
        read(dir)?.into_iter().filter(|p| p.is_dir()).collect()
    };
    for d in dirs {
        out.extend(
            read(&d)?
                .into_iter()
                .filter(|p| p.extension().is_some_and(|x| x == "jsonl")),
        );
    }
    Ok(out)
}

fn run_eval_harness(days: u32) -> Result<ExitCode> {
    let since = now_secs()? - i64::from(days) * 86_400;
    let cutoff = std::time::SystemTime::UNIX_EPOCH
        + std::time::Duration::from_secs(u64::try_from(since).unwrap_or(0));
    let mut files = jsonl_files(
        &dizzi_contracts::paths::dizzi_home()?.join("sessions"),
        true,
    )?;
    // Every Claude Code profile in the home directory (~/.claude,
    // ~/.claude-<name>), as dizzid reads them.
    // A home that does not exist has no profiles; one that cannot be read
    // is an error, not an empty Claude Code column.
    let home = dizzi_contracts::paths::user_home()?;
    let entries = match std::fs::read_dir(&home) {
        Ok(e) => e.collect::<std::io::Result<Vec<_>>>(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
    .with_context(|| format!("list {}", home.display()))?;
    for e in entries {
        let p = e.path();
        if p.is_dir()
            && p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(".claude"))
        {
            files.extend(jsonl_files(&p.join("projects"), false)?);
        }
    }
    let mut sessions = Vec::new();
    for f in files {
        // A file last written before the window cannot start in it.
        let modified = std::fs::metadata(&f)
            .and_then(|m| m.modified())
            .with_context(|| format!("stat {}", f.display()))?;
        if modified < cutoff {
            continue;
        }
        let text = std::fs::read_to_string(&f).with_context(|| format!("read {}", f.display()))?;
        sessions.extend(eval_harness::session(&text));
    }
    print!(
        "{}",
        eval_harness::render(&eval_harness::tally(&sessions, since), days)
    );
    Ok(ExitCode::SUCCESS)
}

fn now_secs() -> Result<i64> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("system clock before 1970")?
        .as_secs() as i64)
}

#[derive(Subcommand)]
enum BenchCmd {
    /// Turn a repository's history into screened tasks. Clones it into
    /// ~/.dizzi/bench/repos; the checkout given is only read.
    Mine {
        /// The repository to read (a local checkout).
        source: PathBuf,
        /// Path prefixes that hold tests (repeatable), e.g. tests/unit/.
        #[arg(long = "tests", required = true)]
        tests: Vec<String>,
        /// Path prefixes that hold code (repeatable), e.g. src/.
        #[arg(long = "code", required = true)]
        code: Vec<String>,
        /// The whole suite, run from the repository root.
        #[arg(long)]
        test_cmd: String,
        /// Name for the clone and its tasks (default: the directory name).
        #[arg(long)]
        name: Option<String>,
        #[arg(long, default_value_t = 20)]
        max_tasks: usize,
        /// Commits changing more lines of code are left out.
        #[arg(long, default_value_t = 400)]
        max_code_lines: u32,
    },
    /// Run every task with every arm, skipping runs already recorded.
    Run {
        /// Only this repository's tasks.
        #[arg(long)]
        repo: Option<String>,
        /// Only these task ids (repeatable).
        #[arg(long = "task")]
        tasks: Vec<String>,
        /// Comma-separated: full, no-header, no-gating, claude.
        #[arg(long, default_value = "full,no-header,no-gating,claude")]
        arms: String,
        #[arg(long, default_value_t = 2)]
        repeats: u32,
        /// Runs at a time.
        #[arg(long, default_value_t = 3)]
        jobs: usize,
        /// Stop starting runs once the dizzi run arms have spent this many
        /// dollars at list price in this invocation.
        #[arg(long, default_value_t = 25.0)]
        max_cost: f64,
        /// Minutes before a run is stopped.
        #[arg(long, default_value_t = 20)]
        timeout_mins: u64,
        #[arg(long, default_value = dizzi_loop::api::DEFAULT_MODEL)]
        model: String,
        /// Run the dizzi run arms' shell commands unconfined (required off
        /// macOS).
        #[arg(long)]
        no_sandbox: bool,
    },
    /// The comparison of the recorded runs, as markdown.
    Report,
}

fn run_bench(action: BenchCmd) -> Result<ExitCode> {
    let b = bench::Bench::new(&paths::dizzi_home()?);
    match action {
        BenchCmd::Mine {
            source,
            tests,
            code,
            test_cmd,
            name,
            max_tasks,
            max_code_lines,
        } => bench::mine(
            &b,
            &bench::MineArgs {
                source,
                name,
                layout: dizzi_bench::task::Layout {
                    tests,
                    code,
                    max_code_lines,
                },
                test_cmd,
                max_tasks,
            },
        )?,
        BenchCmd::Run {
            repo,
            tasks,
            arms,
            repeats,
            jobs,
            max_cost,
            timeout_mins,
            model,
            no_sandbox,
        } => {
            let arms = arms
                .split(',')
                .map(|a| {
                    dizzi_bench::record::Arm::parse(a.trim())
                        .with_context(|| format!("unknown arm {a:?}"))
                })
                .collect::<Result<Vec<_>>>()?;
            bench::run(
                &b,
                bench::RunArgs {
                    repo,
                    tasks,
                    arms,
                    repeats,
                    jobs,
                    max_cost,
                    timeout: std::time::Duration::from_secs(timeout_mins * 60),
                    dizzi_bin: std::env::current_exe().context("the dizzi binary")?,
                    claude_bin: std::env::var("DIZZI_BENCH_CLAUDE")
                        .unwrap_or_else(|_| "claude".into()),
                    model,
                    prices: BTreeMap::new(),
                    chat: None,
                    no_sandbox,
                },
            )?
        }
        BenchCmd::Report => print!("{}", bench::report(&b)?),
    }
    Ok(ExitCode::SUCCESS)
}

/// Whether `dizzi run --model <model>` (None: the last-used model) could
/// build its model, for dizzid's startup notices. Reads keys and tables
/// only; no request is sent.
fn dizzi_agent_ready(model: Option<&str>) -> std::result::Result<(), String> {
    let ready = || -> Result<()> {
        let home = paths::dizzi_home()?;
        let provider = match model {
            Some(m) => dizzi_loop::api::parse_model(m)?.0,
            None => crate::last::load(&home)?.settings()?.provider,
        };
        run::build_model(&home, &provider).map(|_| ())
    };
    ready().map_err(|e| format!("{e:#}"))
}

fn run_agent(args: run::RunArgs) -> Result<ExitCode> {
    let home = paths::dizzi_home()?;
    let socket = paths::socket_path(&home);
    run::run(args, &home, socket).map(ExitCode::from)
}

fn run_providers() -> Result<ExitCode> {
    run::providers(&paths::dizzi_home()?).map(ExitCode::from)
}

fn run_eval_intentions(days: u32) -> Result<ExitCode> {
    let r: IntentionReport = client()?.call(
        rpc::INTENTION_REPORT,
        &IntentionReportRequest {
            since: now_secs()? - i64::from(days) * 86_400,
        },
    )?;
    print!("{}", later::render_report(&r, days));
    Ok(ExitCode::SUCCESS)
}

fn run_mcp(action: McpAction) -> Result<ExitCode> {
    let home = paths::dizzi_home()?;
    match action {
        McpAction::Import {
            from,
            dry_run,
            names,
        } => mcp::import_cmd(&home, from, names, dry_run)?,
        McpAction::List => mcp::list_cmd(&home)?,
        McpAction::Check { names } => {
            if !mcp::check_cmd(&home, names)? {
                return Ok(ExitCode::FAILURE);
            }
        }
        McpAction::Login { name, no_browser } => mcp::login_cmd(&home, &name, !no_browser)?,
        McpAction::Logout { name } => mcp::logout_cmd(&home, &name)?,
    }
    Ok(ExitCode::SUCCESS)
}

fn run_later(action: LaterAction) -> Result<ExitCode> {
    let c = client()?;
    let cwd = || -> Result<String> { Ok(std::env::current_dir()?.display().to_string()) };
    match action {
        LaterAction::Add { on, at, text } => {
            let text = text.join(" ");
            if text.trim().is_empty() {
                bail!("usage: dizzi later add [--on YYYY-MM-DD | --at PLACE] <what to do>");
            }
            let i: Intention = c.call(
                rpc::INTENTION_ADD,
                &NewIntention {
                    cwd: cwd()?,
                    on,
                    at,
                    text,
                },
            )?;
            print!("added {}", later::render_list(&[i]));
        }
        LaterAction::List { all_repos, all } => {
            let is: Vec<Intention> = c.call(
                rpc::INTENTION_LIST,
                &ListIntentions {
                    cwd: if all_repos { None } else { Some(cwd()?) },
                    all,
                },
            )?;
            print!("{}", later::render_list(&is));
        }
        LaterAction::Done { id } => {
            let i: Intention = c.call(
                rpc::INTENTION_CLOSE,
                &CloseIntention {
                    id,
                    state: "done".into(),
                    reason: None,
                },
            )?;
            println!("{} done", i.id);
        }
        LaterAction::Judge { dry_run } => {
            let r: JudgeReport = c
                .with_timeout(std::time::Duration::from_secs(3 * 3600))
                .call(rpc::INTENTION_JUDGE, &JudgeRequest { dry_run })?;
            print!("{}", later::render_judge(&r, dry_run));
        }
        LaterAction::Drop { id, why } => {
            let i: Intention = c.call(
                rpc::INTENTION_CLOSE,
                &CloseIntention {
                    id,
                    state: "dropped".into(),
                    reason: why,
                },
            )?;
            println!("{} dropped", i.id);
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn run_memory(action: MemoryAction) -> Result<ExitCode> {
    let c = client()?;
    let cwd = || -> Result<String> { Ok(std::env::current_dir()?.display().to_string()) };
    match action {
        MemoryAction::Add {
            place,
            cue,
            verify,
            text,
        } => {
            let text = text.join(" ");
            if text.trim().is_empty() {
                bail!("usage: dizzi memory add --place <place> [--cue RE] [--verify CHECK] <text>");
            }
            let m: Memory = c.call(
                rpc::MEMORY_ADD,
                &NewMemory {
                    cwd: cwd()?,
                    place,
                    cue,
                    text,
                    verifier: verify,
                },
            )?;
            println!("{} added at {} in {}", m.id, m.place, m.repo_id);
        }
        MemoryAction::List {
            all_repos,
            rejected,
        } => {
            let ms: Vec<Memory> = c.call(
                rpc::MEMORY_LIST,
                &ListMemories {
                    cwd: if all_repos { None } else { Some(cwd()?) },
                    include_rejected: rejected,
                },
            )?;
            if ms.is_empty() {
                println!("no memories");
            }
            for m in ms {
                let text: String = m.text.chars().take(70).collect();
                println!(
                    "{}  {:<9} {:.2}  shown {:>3} withheld {:>3}  {}  {text}",
                    m.id, m.state, m.weight, m.shown, m.withheld, m.place
                );
            }
        }
        MemoryAction::Show { id } => {
            let m: Memory = c.call(rpc::MEMORY_GET, &MemoryRef { id })?;
            print_memory(&m);
        }
        MemoryAction::Reject { id } => {
            let m: Memory = c.call(rpc::MEMORY_REJECT, &MemoryRef { id })?;
            println!("{} rejected", m.id);
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn print_memory(m: &Memory) {
    println!("id:        {}", m.id);
    println!("repo:      {}", m.repo_id);
    println!("place:     {}", m.place);
    if let Some(c) = &m.cue {
        println!("cue:       {c}");
    }
    if let Some(v) = &m.verifier {
        match (m.next_verify_at, m.verify_interval_days) {
            (Some(at), Some(days)) => println!(
                "verifier:  {v} (next run {} UTC, every {days} day{})",
                dizzi_episodes::prompts::format_utc(at),
                if days == 1 { "" } else { "s" }
            ),
            _ => println!("verifier:  {v} (runs at the next sleep)"),
        }
    }
    if let Some(into) = &m.merged_into {
        println!("merged:    into {into}");
    }
    println!(
        "state:     {} (weight {:.2}, from {})",
        m.state, m.weight, m.source
    );
    if !m.evidence.is_empty() {
        println!("evidence:  {}", m.evidence.join(", "));
    }
    println!("surfaced:  shown {}, withheld {}", m.shown, m.withheld);
    println!("text:      {}", m.text);
}

fn run_sleep(days: Option<u32>, dry_run: bool) -> Result<ExitCode> {
    // A run calls a model once per repo, each bounded by the daemon.
    let c = client()?.with_timeout(std::time::Duration::from_secs(3 * 3600));
    let r: SleepReport = c.call(rpc::MEMORY_SLEEP, &SleepRequest { days, dry_run })?;
    match &r.diff_path {
        Some(p) => {
            let text = std::fs::read_to_string(p).with_context(|| format!("read {p}"))?;
            println!("{text}");
            println!("(diff saved to {p})");
        }
        None => println!("{} {}", r.run_id, r.status),
    }
    Ok(if r.status == "failed" || r.error.is_some() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

/// Reports without starting dizzid: status is how you find out it is down.
fn run_ps() -> Result<ExitCode> {
    let home = paths::dizzi_home()?;
    if std::io::IsTerminal::is_terminal(&std::io::stderr()) {
        ps::view(&home, run::paint(theme::THEMES[0]))?;
    } else {
        ps::print(&home)?;
    }
    Ok(ExitCode::SUCCESS)
}

fn run_status() -> Result<ExitCode> {
    let c = DaemonClient::new(paths::socket_path(&paths::dizzi_home()?));
    match c.call::<_, Pong>(rpc::PING, &serde_json::json!({})) {
        Ok(p) => {
            println!(
                "dizzid {} running on {} (pid {})",
                p.version,
                c.socket().display(),
                p.pid
            );
            for n in &p.notices {
                println!("  {n}");
            }
            Ok(ExitCode::SUCCESS)
        }
        Err(ClientError::Unreachable { path, .. }) => {
            println!("dizzid not running (no socket at {path}); start it with: dizzi daemon &");
            Ok(ExitCode::FAILURE)
        }
        Err(e) => Err(e.into()),
    }
}

fn run_fb(args: FbArgs) -> Result<ExitCode> {
    let c = client()?;
    match args.action {
        Some(FbAction::List { all }) => {
            let notes: Vec<FeedbackNote> = c.call(
                rpc::FEEDBACK_LIST,
                &ListFeedback {
                    include_closed: all,
                },
            )?;
            if notes.is_empty() {
                println!("no {}notes", if all { "" } else { "open " });
            }
            for n in notes {
                println!("{}", one_line(&n));
            }
        }
        Some(FbAction::Show { id }) => {
            let n: FeedbackNote = c.call(rpc::FEEDBACK_GET, &GetFeedback { id })?;
            print_note(&n);
        }
        Some(FbAction::Set { id, status, reply }) => {
            let Some(status) = FeedbackStatus::parse(&status) else {
                bail!("unknown status {status:?} (new, working, resolved, wontfix, needs-human)");
            };
            let n: FeedbackNote = c.call(
                rpc::FEEDBACK_SET_STATUS,
                &StatusUpdate {
                    id,
                    status,
                    reply,
                    branch: None,
                },
            )?;
            println!("{}", one_line(&n));
        }
        None => {
            let comment = args.comment.join(" ");
            if comment.trim().is_empty() {
                bail!("usage: dizzi fb <comment> [--last N] [--transcript PATH] [--no-anchor]");
            }
            let cwd = std::env::current_dir()?;
            let anchor = if args.no_anchor {
                FeedbackAnchor::Unanchored
            } else {
                let path = match args.transcript {
                    Some(p) => Some(p),
                    None => transcript::latest_for_dir(&cwd)?,
                };
                match path {
                    Some(p) => FeedbackAnchor::ClaudeTranscript {
                        session_id: p
                            .file_stem()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                        transcript_path: p.display().to_string(),
                        turns_back: args.last,
                    },
                    None => {
                        eprintln!(
                            "dizzi: no Claude Code transcript found for {}; note is unanchored",
                            cwd.display()
                        );
                        FeedbackAnchor::Unanchored
                    }
                }
            };
            let res: CreateFeedbackResult = c.call(
                rpc::FEEDBACK_CREATE,
                &NewFeedback {
                    comment,
                    anchor,
                    cwd: Some(cwd.display().to_string()),
                    source: FeedbackSource::Cli,
                },
            )?;
            println!(
                "{} recorded ({} events anchored)",
                res.note.id, res.note.anchored_entries
            );
            for w in res.warnings {
                eprintln!("dizzi: warning: {w}");
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn one_line(n: &FeedbackNote) -> String {
    let comment: String = n.comment.chars().take(60).collect();
    format!(
        "{}  {:<11}  {}  {:?}",
        n.id,
        n.status.as_str(),
        n.branch.as_deref().unwrap_or("-"),
        comment
    )
}

fn print_note(n: &FeedbackNote) {
    println!("id:       {}", n.id);
    println!("status:   {}", n.status.as_str());
    println!("comment:  {}", n.comment);
    println!(
        "source:   {} ({} events anchored)",
        n.source.as_str(),
        n.anchored_entries
    );
    if let Some(b) = &n.branch {
        println!("branch:   {b}");
    }
    if let Some(u) = &n.pr_url {
        println!("pr:       {u}");
    }
    if let Some(r) = &n.reply {
        println!("reply:\n{r}");
    }
}
