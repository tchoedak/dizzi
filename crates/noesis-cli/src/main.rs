//! `noesis`: CliEntry, HookEntry and (later) McpToolEntry.

mod episode_hooks;
mod eval;
mod hook;
mod transcript;
mod util;

use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use noesis_client::{ClientError, DaemonClient};
use noesis_contracts::{
    paths, rpc, CreateFeedbackResult, Episode, FeedbackAnchor, FeedbackNote, FeedbackSource,
    FeedbackStatus, GateReport, GateReportRequest, GetFeedback, ListEpisodes, ListFeedback,
    NewFeedback, Pong, StatusUpdate,
};

use crate::episode_hooks::HookKind;

#[derive(Parser)]
#[command(name = "noesis", version, about = "Noesis coding agent harness")]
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
    /// Check whether noesisd is running.
    Status,
    /// Recent episodes (recorded tool calls), newest first.
    Episodes {
        /// Only this session.
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: u32,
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
    /// next, prediction accuracy and loop length. Reads noesisd's records.
    Gate {
        /// Look back this many days.
        #[arg(long, default_value_t = 14)]
        days: u32,
    },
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
    let cli = Cli::parse();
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
        Cmd::Fb(args) => run_fb(args),
        Cmd::Status => run_status(),
        Cmd::Episodes { session, limit } => run_episodes(session, limit),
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
    };
    match res {
        Ok(code) => code,
        Err(e) => {
            eprintln!("noesis: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn client() -> Result<DaemonClient> {
    Ok(DaemonClient::new(
        paths::socket_path(&paths::noesis_home()?),
    ))
}

fn run_prompt_submit() -> Result<ExitCode> {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .context("read hook input")?;
    let home = paths::noesis_home()?;
    if let Some(out) = hook::prompt_submit(&input, &home, &client()?)? {
        println!("{out}");
    }
    Ok(ExitCode::SUCCESS)
}

/// Never fails the host session: problems are reported as a hook message.
fn run_episode_hook(kind: HookKind) -> Result<ExitCode> {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .context("read hook input")?;
    let home = paths::noesis_home()?;
    if let Some(out) = episode_hooks::handle(kind, &input, &home, &client()?) {
        println!("{out}");
    }
    Ok(ExitCode::SUCCESS)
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
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("system clock before 1970")?
        .as_secs() as i64;
    let r: GateReport = client()?.call(
        rpc::GATE_REPORT,
        &GateReportRequest {
            since: now - i64::from(days) * 86_400,
        },
    )?;
    eval::print_gate(&r, days);
    Ok(ExitCode::SUCCESS)
}

fn run_status() -> Result<ExitCode> {
    let c = client()?;
    match c.call::<_, Pong>(rpc::PING, &serde_json::json!({})) {
        Ok(p) => {
            println!("noesisd {} running on {}", p.version, c.socket().display());
            Ok(ExitCode::SUCCESS)
        }
        Err(ClientError::Unreachable { path, .. }) => {
            println!("noesisd not running (no socket at {path}); start it with: noesisd &");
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
                bail!("usage: noesis fb <comment> [--last N] [--transcript PATH] [--no-anchor]");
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
                            "noesis: no Claude Code transcript found for {}; note is unanchored",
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
                eprintln!("noesis: warning: {w}");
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
