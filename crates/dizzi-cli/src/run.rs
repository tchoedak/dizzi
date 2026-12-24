//! `dizzi run`: dizzi's own agent loop in a plain line REPL, or for one
//! prompt with `-p`. The review runs in the background after each turn; if
//! it finds something, the session continues with its findings, as a
//! Claude Code wake does.

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use dizzi_client::DaemonClient;
use dizzi_loop::agent::{Agent, Failover, Origin, TurnEnd};
use dizzi_loop::anthropic::Anthropic;
use dizzi_loop::api::{parse_model, Effort, Model, Pricing, Provider, Settings, Spent, Usage};
use dizzi_loop::chat::Chat;
use dizzi_loop::failover::{self, Billing, Family, Review};
use dizzi_loop::gating::GateStats;
use dizzi_loop::harness::{Daemon, Detached, Harness};
use dizzi_loop::mcp::{Mcp, McpTool, Started};
use dizzi_loop::responses::Responses;
use dizzi_loop::tools::Workspace;
use dizzi_loop::view::{Plain, View};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};

use crate::editor::{Choice, Command as MenuCommand};
use crate::focus::{summary_lines, Focus, Line, Style, Summary};
use crate::gutter::{Composer, Receipt, Ui};
use crate::mascot::{Face, DOZING};
use crate::prompt::Read;
use crate::theme::{Palette, Theme, THEMES};
use crate::tty::Tty;

/// Review wakes followed in one `-p` run.
const MAX_WAKES: usize = 3;

/// The line under the banner. It fits 80 columns, so it never wraps mid-word
/// in a terminal of common width; `/model` or `/effort` alone says more.
const HELP: &str = "Ctrl-C interrupts · /model /effort /providers /mcp /new /resume · twice quits";

/// Two Ctrl-Cs at the prompt this close together quit.
const QUIT_WINDOW: Duration = Duration::from_secs(2);

pub struct RunArgs {
    pub prompt: Option<String>,
    /// A session id, or "" for the newest in this workspace.
    pub resume: Option<String>,
    /// `provider:model`, or a bare Anthropic model name.
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub max_tokens: Option<u32>,
    pub sandbox: bool,
    pub daemon: bool,
    pub review: bool,
    pub header: bool,
    pub gating: bool,
    /// Context, in tokens, at which the session naps; `None` never does.
    pub nap_at: Option<u64>,
    /// Offer the server-side web tools (false: `--no-web`).
    pub web: bool,
    /// Connect to the MCP servers in `mcp.toml` (false: `--no-mcp`).
    pub mcp: bool,
    /// Go on with a fallback model when usage runs out (false:
    /// `--no-failover`).
    pub failover: bool,
    /// Fill the /model and /resume menus from the providers and sessions
    /// (false: `--no-complete`, the pools' ablation).
    pub complete: bool,
    /// Print turns as plain lines even at a terminal (`--plain`).
    pub plain: bool,
    /// Print steps the live box pruned into scrollback (false: `--no-spill`).
    pub spill: bool,
    /// The view at a terminal (`--ui`); without one, `DIZZI_UI`, else the
    /// gutter view.
    pub ui: Option<String>,
    /// The color theme (`--theme`); without one, `DIZZI_THEME`, else the
    /// default.
    pub theme: Option<String>,
    /// Change nothing (`--read-only`); needs the sandbox.
    pub read_only: bool,
    /// Directories beyond the workspace the file tools may use (`--add-dir`).
    pub add_dirs: Vec<PathBuf>,
    /// Where `-p`'s final answer is written (`--output`).
    pub output: Option<PathBuf>,
    /// Keep no transcript and leave the last-used settings (`--ephemeral`).
    pub ephemeral: bool,
}

/// How turns reach the screen: the live box at a terminal, else plain
/// lines.
struct Screen {
    focus: Option<Focus>,
    /// Which view the focus draws.
    ui: Ui,
    /// The terminal the human types at, quieted while a turn runs.
    tty: Option<Tty>,
    /// Where prices are configured (`providers.toml`).
    home: PathBuf,
}

impl Screen {
    /// How a model's tokens are priced. A config that no longer reads
    /// prices it as unknown, which the cost line says.
    fn price(&self, p: &Provider, model: &str) -> Pricing {
        dizzi_loop::providers::pricing(&self.home, p, model).unwrap_or(Pricing::Unknown)
    }

    /// The session's cost: each model's tokens at its own price.
    fn session(&self, spent: &[Spent]) -> String {
        session_dollars(spent, &|p, m| self.price(p, m))
    }
}

/// The session's MCP servers: those in `mcp.toml` for a new session, the
/// latest recorded tools for a resumed one (only /mcp changes the list;
/// `--no-mcp` cannot drop it). A required server that did not start stops
/// the run here.
fn start_mcp(
    home: &Path,
    root: &Path,
    recorded: Option<&Vec<McpTool>>,
    on: bool,
) -> Result<(Mcp, Vec<Started>)> {
    let (mcp, started) = match recorded {
        Some(r) if !r.is_empty() && !on => {
            anyhow::bail!("this session has recorded MCP tools; resume it without --no-mcp")
        }
        Some(r) if !r.is_empty() => {
            let mut cfg = dizzi_loop::mcp::config::load(home)?;
            cfg.servers.retain(|_, s| s.enabled && s.applies_in(root));
            Mcp::resume(r.clone(), &cfg, home, &dizzi_loop::mcp::env_var)
        }
        Some(_) => (Mcp::none(), Vec::new()),
        None if !on => (Mcp::none(), Vec::new()),
        None => {
            let cfg = dizzi_loop::mcp::config::load(home)?;
            Mcp::start(&cfg, home, root, &dizzi_loop::mcp::env_var)
        }
    };
    check_required(&started)?;
    Ok((mcp, started))
}

pub(crate) fn check_required(started: &[Started]) -> Result<()> {
    if let Some(s) = started.iter().find(|s| s.required && s.result.is_err()) {
        anyhow::bail!(
            "the MCP server {} is required and did not start: {}",
            s.server,
            s.result.as_ref().err().map_or("", String::as_str)
        );
    }
    Ok(())
}

/// The startup line for MCP: each server's tools, or why it is not there.
fn mcp_line(started: &[Started], on: bool) -> Option<String> {
    if !on {
        return Some("mcp: off".into());
    }
    if started.is_empty() {
        return None;
    }
    let parts: Vec<String> = started
        .iter()
        .map(|s| match &s.result {
            Ok((_, n, held)) if *held > 0 => format!("{} ({n} tools, {held} held back)", s.server),
            Ok((_, n, _)) => format!("{} ({n} tools)", s.server),
            Err(e) => format!(
                "{} FAILED: {}",
                s.server,
                e.lines().next().unwrap_or_default()
            ),
        })
        .collect();
    Some(format!("mcp: {}", parts.join(" · ")))
}

/// `path` with the home directory as `~`.
pub(crate) fn tilde(path: &Path) -> String {
    match dizzi_contracts::paths::user_home() {
        Ok(home) => match path.strip_prefix(&home) {
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => path.display().to_string(),
        },
        Err(_) => path.display().to_string(),
    }
}

/// The theme named by `--theme`, else `DIZZI_THEME`, else the last one
/// used (`last`, already checked), else the default. A name that is no
/// theme is an error even where nothing is colored, so a typo never passes
/// unseen.
fn theme(flag: Option<&str>, last: Option<&'static Theme>) -> Result<&'static Theme> {
    let env = std::env::var("DIZZI_THEME")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let (name, from) = match (flag, env.as_deref()) {
        (Some(n), _) => (n, "--theme"),
        (None, Some(n)) => (n, "DIZZI_THEME"),
        (None, None) => return Ok(last.unwrap_or(THEMES[0])),
    };
    crate::theme::named(name).map_err(|e| anyhow::anyhow!("{from}: {e}"))
}

/// The colors to draw in, if any: `theme` at the terminal's depth.
pub(crate) fn paint(theme: &'static Theme) -> Option<Palette> {
    color().then(|| Palette {
        theme,
        depth: crate::theme::depth(std::env::var("COLORTERM").ok().as_deref()),
    })
}

/// Color unless `NO_COLOR` is set or the terminal is dumb.
fn color() -> bool {
    std::env::var_os("NO_COLOR").map_or(true, |v| v.is_empty())
        && std::env::var("TERM").map_or(true, |t| t != "dumb")
}

/// What the face means, in words, for a finished turn's line.
fn verdict(stop_reason: &str, face: Face) -> &'static str {
    match stop_reason {
        "interrupted" => "interrupted",
        "refusal" => "declined",
        "max_steps" => "stopped after too many requests",
        _ => match face {
            Face::Verified => "verified",
            Face::Unverified => "unverified: code changed after the last passing check",
            _ => "",
        },
    }
}

/// Runs one turn and shows it; returns how it ended and the face it left.
fn run_turn(
    screen: &Screen,
    agent: &mut Agent,
    text: &str,
    origin: Origin,
) -> Result<(TurnEnd, Face)> {
    let Some(focus) = &screen.focus else {
        let end = agent.turn(text, origin)?;
        let p = screen.price(&agent.settings.provider, &agent.settings.model);
        eprintln!(
            "{}",
            cost_line(&end.usage, &p, &screen.session(&agent.spent))
        );
        if let Some(g) = gate_line(&agent.gate.stats) {
            eprintln!("{g}");
        }
        let face = Face::after(&end.stop_reason, agent.ledger());
        return Ok((end, face));
    };
    if let Some(t) = &screen.tty {
        t.hush().context("quiet the terminal for the turn")?;
    }
    focus.begin();
    let r = agent.turn(text, origin);
    let fin = focus.end();
    if let Some(t) = &screen.tty {
        t.restore().context("restore the terminal")?;
    }
    let end = r?;
    let face = Face::after(&end.stop_reason, agent.ledger());
    let paint = focus.paint();
    let model = screen.price(&agent.settings.provider, &agent.settings.model);
    let width = crossterm::terminal::size().map_or(80, |(w, _)| w as usize);
    if screen.ui == Ui::Gutter {
        print!(
            "{}",
            gutter_end(
                agent,
                &end,
                face,
                &fin,
                &dollars(&end.usage, &model),
                paint,
                width
            )
        );
        std::io::stdout().flush()?;
        return Ok((end, face));
    }
    let lines = summary_lines(
        &Summary {
            face,
            calls: fin.calls,
            took: fin.took,
            cost: &dollars(&end.usage, &model),
            context: &k(agent.ledger().context_tokens),
            session: &screen.session(&agent.spent),
            verdict: verdict(&end.stop_reason, face),
        },
        width.saturating_sub(1),
    );
    let mut out = String::new();
    for l in lines {
        out.push_str(&l.render(paint));
        out.push('\n');
    }
    for n in fin.notes.iter().filter(|n| *n != "dizzi: interrupted") {
        let l = Line::new()
            .push(Style::Yellow, "! ")
            .push(Style::Dim, n.as_str());
        out.push_str(&l.render(paint));
        out.push('\n');
    }
    if let Some(g) = gate_line(&agent.gate.stats) {
        out.push_str(&Line::new().push(Style::Faint, g).render(paint));
        out.push('\n');
    }
    let answer = end.text.trim();
    if !answer.is_empty() {
        out.push('\n');
        if paint.is_some() {
            for l in crate::focus::answer(answer, width.saturating_sub(1)) {
                out.push_str(&l.render(paint));
                out.push('\n');
            }
        } else {
            out.push_str(&crate::focus::wrap(answer, width.saturating_sub(1)));
            out.push('\n');
        }
    }
    print!("{out}");
    std::io::stdout().flush()?;
    Ok((end, face))
}

/// The settings the gutter view's banner names: only those that differ
/// from the defaults, since those are what an ablation changed.
/// `run` is `(header, gating, nap_at)` as the run was asked for.
fn changed_settings(
    run: (bool, bool, Option<u64>),
    nap: &str,
    web: &str,
    agent: &Agent,
    theme: &Theme,
) -> Vec<String> {
    let (header, gating, nap_at) = run;
    let mut out = Vec::new();
    if !header {
        out.push("header off".to_string());
    }
    if !gating {
        out.push("gating off".to_string());
    }
    if nap_at != Some(dizzi_loop::nap::DEFAULT_NAP_AT) {
        out.push(format!("nap {nap}"));
    }
    if !agent.settings.web {
        out.push(format!("web {web}"));
    }
    if theme.name != THEMES[0].name {
        out.push(format!("theme {}", theme.name));
    }
    out
}

/// A note under the receipt: `!` in the gutter, the text wrapped at spaces
/// past it, so the terminal never breaks a word.
fn note_rows(note: &str, width: usize) -> Vec<Line> {
    const GUTTER: usize = 7;
    let text = crate::focus::wrap(note, width.saturating_sub(GUTTER + 1));
    text.lines()
        .enumerate()
        .map(|(i, row)| {
            let mark = if i == 0 { "!" } else { " " };
            Line::new()
                .push(Style::Plain, "  ")
                .push(Style::Yellow, mark)
                .push(Style::Plain, "    ")
                .push(Style::Dim, row)
        })
        .collect()
}

/// What the gutter view prints after a turn: the answer only if it did
/// not stream (a provider that sends it whole), then the receipt, dizzi's
/// notes and the gate's line, past the gutter.
fn gutter_end(
    agent: &Agent,
    end: &TurnEnd,
    face: Face,
    fin: &crate::focus::Finished,
    cost: &str,
    paint: Option<crate::theme::Palette>,
    width: usize,
) -> String {
    let mut lines: Vec<Line> = Vec::new();
    let answer = end.text.trim();
    if !fin.shown && !answer.is_empty() {
        let mut c = Composer::new(paint.is_some());
        lines.extend(c.push(answer, width));
        lines.extend(c.finish(width));
    }
    let reason = match (face, &agent.ledger().last_check) {
        (Face::Verified, Some(c)) => {
            format!("{} passed after the last edit", command_short(&c.command))
        }
        _ => String::new(),
    };
    lines.push(Line::new());
    lines.extend(crate::gutter::receipt(
        &Receipt {
            face,
            calls: fin.calls,
            took: fin.took,
            cost,
            verdict: verdict(&end.stop_reason, face),
            reason: &reason,
        },
        width.saturating_sub(1),
    ));
    for n in fin.notes.iter().filter(|n| *n != "dizzi: interrupted") {
        lines.extend(note_rows(n, width));
    }
    if let Some(g) = gate_line(&agent.gate.stats) {
        lines.push(
            Line::new()
                .push(Style::Plain, " ".repeat(crate::gutter::GUTTER))
                .push(Style::Faint, g),
        );
    }
    lines.iter().map(|l| l.render(paint) + "\n").collect()
}

/// A check's command for the receipt: its first line, at most 48 columns.
fn command_short(command: &str) -> String {
    let first = command.lines().next().unwrap_or_default().trim();
    Line::new()
        .push(Style::Plain, first)
        .fit(48)
        .0
        .into_iter()
        .map(|(_, s)| s)
        .collect()
}

enum Input {
    Line(String),
    /// A review's findings, for the session that turn was in.
    Wake {
        session: String,
        text: String,
    },
    /// Ctrl-C at the prompt.
    Interrupt,
    Eof,
}

/// The repo root containing `cwd`, else `cwd`.
fn workspace_root(cwd: &Path) -> PathBuf {
    Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| cwd.to_path_buf())
}

fn k(n: u64) -> String {
    if n >= 1000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

fn dollars(u: &Usage, p: &Pricing) -> String {
    match p.dollars(u) {
        Some(d) => format!("~${d:.2}"),
        None if *p == Pricing::Plan => PLAN.into(),
        None if u.unreported => "tokens unreported".into(),
        None => "price unknown".into(),
    }
}

/// What a model on a ChatGPT plan costs, as shown: the plan, not dollars.
const PLAN: &str = "ChatGPT plan";

/// Which instruction files the system prompt holds, so a missing or cut
/// one is seen at startup, not discovered from the model's behavior.
fn instructions_line(loaded: &[dizzi_loop::instructions::Loaded], resumed: bool) -> String {
    if resumed {
        return "as the session started (its system prompt is reused)".into();
    }
    if loaded.is_empty() {
        return "none (no ~/.dizzi/AGENTS.md, Claude Code CLAUDE.md or repository AGENTS.md)"
            .into();
    }
    loaded
        .iter()
        .map(|l| {
            let mut s = l.name.clone();
            if l.included > 0 {
                s.push_str(&format!(" (+{} included)", l.included));
            }
            if let Some(total) = l.cut_from {
                s.push_str(&format!(" CUT from {total} characters"));
            }
            s
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Web searches are billed apart from tokens and not in the dollars.
fn searches(u: &Usage) -> String {
    match u.web_searches {
        0 => String::new(),
        1 => " · 1 web search".into(),
        n => format!(" · {n} web searches"),
    }
}

/// A session's cost from each model's share. Where one share has no
/// price, the known part is shown with `+?`, so a switch to an unpriced
/// model never makes the rest look free or unknown.
pub fn session_dollars(spent: &[Spent], price: &dyn Fn(&Provider, &str) -> Pricing) -> String {
    let (mut sum, mut priced, mut unknown, mut unreported) = (0.0, 0, false, false);
    let mut plan = false;
    for s in spent {
        let p = price(&s.provider, &s.model);
        if p == Pricing::Plan {
            plan = true;
            continue;
        }
        match p.dollars(&s.usage) {
            Some(d) => {
                sum += d;
                priced += 1;
            }
            None if s.usage.unreported => unreported = true,
            None => unknown = true,
        }
    }
    let shown = match (priced, unknown || unreported) {
        // Only the plan: nothing billed per token.
        (0, false) if plan => return PLAN.into(),
        (_, false) => format!("~${sum:.2}"),
        (0, true) if unknown => "price unknown".into(),
        (0, true) => "tokens unreported".into(),
        (_, true) => format!("~${sum:.2}+?"),
    };
    if plan {
        format!("{shown} + {PLAN}")
    } else {
        shown
    }
}

/// `session` is the session's cost (`session_dollars`).
pub fn cost_line(turn: &Usage, model: &Pricing, session: &str) -> String {
    format!(
        "[turn: in {} (cache read {}, written {}) out {}{} · {} | session {session}]",
        k(turn.input),
        k(turn.cache_read),
        k(turn.cache_write),
        k(turn.output),
        searches(turn),
        dollars(turn, model),
    )
}

/// The session's tokens and cost, shown when the REPL ends.
pub fn session_line(total: &Usage, session: &str) -> String {
    format!(
        "[session: in {} (cache read {}, written {}) out {}{} · {session}]",
        k(total.input),
        k(total.cache_read),
        k(total.cache_write),
        k(total.output),
        searches(total),
    )
}

/// Tool output produced and admitted this session (the 8.2 metric), shown
/// once the gate has changed something.
pub fn gate_line(s: &GateStats) -> Option<String> {
    (s.gated_calls > 0).then(|| {
        let pct = 100.0 * (1.0 - s.admitted as f64 / s.raw.max(1) as f64);
        format!(
            "[tool output: {} of {} chars admitted ({pct:.0}% held back), {} calls gated]",
            s.admitted, s.raw, s.gated_calls
        )
    })
}

/// The settings for this run: the flags given, else a resumed session's,
/// else `fresh` (what the last session ran with, over the defaults). A resumed session given another model or effort
/// switches to it, as `/model` and `/effort` do.
/// `web` is false for `--no-web`. A new session gets the web tools where
/// its model has them; a resumed one keeps the tool list it ran with, which
/// its thinking was made with.
pub fn settings_for(
    recorded: Option<&Settings>,
    fresh: &Settings,
    model: Option<String>,
    effort: Option<Effort>,
    max_tokens: Option<u32>,
    web: bool,
) -> Result<Settings> {
    let base = recorded.unwrap_or(fresh).clone();
    let model = model.as_deref().map(parse_model).transpose()?;
    if recorded.is_some_and(|r| r.web && !web) {
        anyhow::bail!(
            "the session ran with the web tools; resuming it without them would drop its thinking"
        );
    }
    let (provider, model) = model.unwrap_or((base.provider, base.model));
    let web = match recorded {
        Some(r) => r.web,
        None => web && provider.caps(&model).web,
    };
    Ok(Settings {
        provider,
        model,
        effort: effort.unwrap_or(base.effort),
        max_tokens: max_tokens.unwrap_or(base.max_tokens),
        web,
    })
}

/// A session transcript in this workspace.
#[derive(Debug, Clone)]
pub struct Found {
    pub id: String,
    pub path: PathBuf,
    pub modified: std::time::SystemTime,
}

/// The sessions that ran in `root`, newest first by their transcripts'
/// change time. None when the sessions directory does not exist yet.
pub fn sessions_in(sessions: &Path, root: &Path) -> Result<Vec<Found>> {
    let entries = match std::fs::read_dir(sessions) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("read {}", sessions.display())),
    };
    let mut found = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().map_or(true, |x| x != "jsonl") {
            continue;
        }
        let file =
            std::fs::File::open(&path).with_context(|| format!("open {}", path.display()))?;
        let mut first = String::new();
        std::io::BufReader::new(file)
            .read_line(&mut first)
            .with_context(|| format!("read {}", path.display()))?;
        let Some((id, cwd)) = dizzi_loop::resume::session_line(&first) else {
            continue;
        };
        if Path::new(&cwd) != root {
            continue;
        }
        let modified = std::fs::metadata(&path)?.modified()?;
        found.push(Found { id, path, modified });
    }
    found.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| a.id.cmp(&b.id)));
    Ok(found)
}

/// The newest session that ran in `root`, by its transcript's change time.
pub fn newest_session(sessions: &Path, root: &Path) -> Result<String> {
    sessions_in(sessions, root)?
        .into_iter()
        .next()
        .map(|f| f.id)
        .ok_or_else(|| anyhow::anyhow!("no dizzi run session to resume in {}", root.display()))
}

/// Sessions `/resume` lists.
const LISTED: usize = 10;

/// `/resume`'s argument: a number in the list (1 is the newest), else a
/// prefix of one session's id. One or two digits are always a number in
/// the list, so one past its end is an error rather than whichever id
/// happens to start with those digits.
fn pick<'a>(arg: &str, all: &'a [Found]) -> Result<&'a Found> {
    let listed = all.len().min(LISTED);
    if arg.len() <= 2 && !arg.is_empty() && arg.bytes().all(|b| b.is_ascii_digit()) {
        let n: usize = arg.parse()?;
        return match n
            .checked_sub(1)
            .and_then(|i| all.get(i))
            .filter(|_| n <= listed)
        {
            Some(f) => Ok(f),
            None => {
                anyhow::bail!("no session {arg} in the list ({listed} listed); /resume lists them")
            }
        };
    }
    let matches: Vec<&Found> = all.iter().filter(|f| f.id.starts_with(arg)).collect();
    match matches.as_slice() {
        [one] => Ok(one),
        [] => anyhow::bail!("no session {arg} in this workspace; /resume lists them"),
        many => anyhow::bail!(
            "{arg} is more than one session: {}",
            many.iter()
                .map(|f| f.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// How long ago, to the largest whole unit.
fn age(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..=59 => "just now".into(),
        60..=3599 => format!("{}m ago", s / 60),
        3600..=86399 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86400),
    }
}

/// A session as `/resume` lists it and its picker shows it: its age,
/// short id, prompt count and first prompt.
fn session_row(f: &Found, o: &dizzi_loop::resume::Outline, now: std::time::SystemTime) -> String {
    let ago = age(now.duration_since(f.modified).unwrap_or_default());
    let prompts = match o.prompts {
        0 => "no prompts".to_string(),
        1 => "1 prompt".to_string(),
        n => format!("{n} prompts"),
    };
    let first = o.first_prompt.as_deref().map_or(String::new(), |p| {
        let line = p.lines().next().unwrap_or_default();
        let short: String = line.chars().take(60).collect();
        let cut = if line.chars().count() > 60 { "…" } else { "" };
        format!("  {short:?}{cut}")
    });
    let short_id: String = f.id.chars().take(8).collect();
    format!("{ago:>9}  {short_id}  {prompts:>10}{first}")
}

/// `/resume` alone: the newest sessions here, numbered, each with its age,
/// short id, prompt count and first prompt; `total` counts them all.
fn listing(
    rows: &[(Found, dizzi_loop::resume::Outline)],
    current: &str,
    total: usize,
    now: std::time::SystemTime,
) -> String {
    let mut out =
        String::from("sessions here, newest first; /resume N or an id prefix takes one up:");
    for (i, (f, o)) in rows.iter().enumerate() {
        let this = if f.id == current { "  (this one)" } else { "" };
        out.push_str(&format!(
            "\n  {:>2}  {}{this}",
            i + 1,
            session_row(f, o, now)
        ));
    }
    if total > rows.len() {
        out.push_str(&format!(
            "\n  and {} older; an id prefix takes up any of them",
            total - rows.len()
        ));
    }
    out
}

/// What a resumed session is said with: its id, prompts so far and the
/// first line of the last one.
fn resumed_note(r: &dizzi_loop::resume::Resumed) -> String {
    format!(
        "resumed session {}: {} prompts so far, last: {}",
        r.session_id,
        r.prompts,
        r.last_prompt.as_deref().map_or("(none)".into(), |p| {
            let p: String = p
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(100)
                .collect();
            format!("{p:?}")
        })
    )
}

/// `/resume [N|id]`: alone, lists the sessions here; with one, closes this
/// session (its cost line) and takes that one up in place, on the model
/// and settings it last ran on, as `dizzi run --resume` would. `web` is
/// false for `--no-web`. On an error the session goes on.
fn resume_here(
    agent: &mut Agent,
    screen: &Screen,
    home: &Path,
    arg: &str,
    web: bool,
) -> Result<String> {
    let all = sessions_in(&home.join("sessions"), &agent.workspace.root)?;
    if arg.is_empty() {
        if all.is_empty() {
            anyhow::bail!(
                "no dizzi run session in {} yet",
                tilde(&agent.workspace.root)
            );
        }
        let rows: Vec<_> = all
            .iter()
            .take(LISTED)
            .map(|f| {
                let text = std::fs::read_to_string(&f.path)
                    .with_context(|| format!("read {}", f.path.display()))?;
                Ok((f.clone(), dizzi_loop::resume::outline(&text)))
            })
            .collect::<Result<_>>()?;
        return Ok(listing(
            &rows,
            &agent.session_id,
            all.len(),
            std::time::SystemTime::now(),
        ));
    }
    let f = pick(arg, &all)?;
    if f.id == agent.session_id {
        anyhow::bail!("already in session {}", f.id);
    }
    let text =
        std::fs::read_to_string(&f.path).with_context(|| format!("read {}", f.path.display()))?;
    let r = dizzi_loop::resume::replay(&text)
        .with_context(|| format!("resume {}", f.path.display()))?;
    // Only to refuse --no-web on a session that had the web tools.
    settings_for(Some(&r.settings), &r.settings, None, None, None, web)?;
    let model = if r.settings.provider == agent.settings.provider {
        agent.model()
    } else {
        build_model(home, &r.settings.provider)
            .with_context(|| format!("model {}", r.settings.model_label()))?
    };
    effort_label(&*model, &r.settings, false)?;
    let closed = format!(
        "closed session {} {}",
        agent.session_id,
        session_line(&agent.total, &screen.session(&agent.spent))
    );
    let note = resumed_note(&r);
    agent.reopen(model, r)?;
    Ok(format!(
        "{closed}\ndizzi: {note} · transcript {}",
        tilde(&agent.transcript_path())
    ))
}

/// The API that serves `provider`'s models.
pub(crate) fn build_model(home: &Path, provider: &Provider) -> Result<Arc<dyn Model>> {
    Ok(match provider {
        Provider::Anthropic => Arc::new(Anthropic::load(home)?),
        Provider::OpenAI => Arc::new(Responses::new(dizzi_loop::providers::load(
            home,
            dizzi_loop::providers::OPENAI,
        )?)),
        Provider::ChatGPT => {
            // Fails now, not at the first request, when nothing is signed in.
            if !dizzi_loop::chatgpt::ready(home)? {
                anyhow::bail!(
                    "not signed in to ChatGPT: run `dizzi providers` and choose ChatGPT plan"
                );
            }
            let home = home.to_path_buf();
            Arc::new(Responses::plan(Box::new(move || {
                dizzi_loop::chatgpt::access_token(&home)
            })))
        }
        Provider::Chat(name) => Arc::new(Chat::new(name, dizzi_loop::providers::load(home, name)?)),
    })
}

/// The effort as shown: its level, or "not sent" where the provider sends
/// none. An effort the provider has no level for is an error, as is one
/// `asked` for that it would not send.
fn effort_label(model: &dyn Model, s: &Settings, asked: bool) -> Result<String> {
    match model.effort(s.effort) {
        Ok(Some(_)) => Ok(s.effort.to_string()),
        Ok(None) if asked => anyhow::bail!(
            "{} is not sent an effort; for models that think, set reasoning_effort = true under [{}] in ~/.dizzi/{}",
            s.provider.name(),
            s.provider.name(),
            dizzi_loop::providers::FILE
        ),
        Ok(None) => Ok("not sent".into()),
        Err(e) => Err(e.context(format!("effort {} on {}", s.effort, s.model_label()))),
    }
}

/// The model and effort, before the prompt; just the model where no
/// effort is sent.
/// The prompt's label: the model and effort, and in the gutter view the
/// context and the session's cost, which the classic view puts on each
/// turn's line instead.
fn label(agent: &Agent, screen: &Screen) -> String {
    match (&screen.focus, screen.ui) {
        (Some(_), Ui::Gutter) => format!(
            "{} · ctx {} · {}",
            prompt_label(agent),
            k(agent.ledger().context_tokens),
            screen.session(&agent.spent)
        ),
        _ => prompt_label(agent),
    }
}

fn prompt_label(agent: &Agent) -> String {
    match agent.model().effort(agent.settings.effort) {
        Ok(None) => agent.settings.model_label(),
        _ => format!(
            "{} · {}",
            agent.settings.model_label(),
            agent.settings.effort
        ),
    }
}

/// A REPL command: `/model`, `/effort`, `/providers`, `/mcp`, `/failover`,
/// `/theme`, `/new` (or `/clear`), `/resume` or `/exit`, with what follows
/// it. Anything else, a path that
/// starts with `/` included, is a prompt.
fn command(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    let (word, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    COMMANDS.contains(&word).then(|| (word, rest.trim()))
}

/// The REPL's commands, in the order the prompt's menu lists them.
const COMMANDS: [&str; 11] = [
    "/model",
    "/effort",
    "/providers",
    "/mcp",
    "/ps",
    "/failover",
    "/theme",
    "/new",
    "/resume",
    "/clear",
    "/exit",
];

/// What the prompt completes before any choices are gathered: the
/// commands, `/effort`'s levels and `/theme`'s names. `/model` and
/// `/resume` take an argument and open a picker of their choices.
fn completions() -> Vec<MenuCommand> {
    COMMANDS
        .iter()
        .map(|c| match *c {
            "/effort" => {
                MenuCommand::with_words(c, Effort::ALL.iter().map(|e| e.as_str().to_string()))
            }
            "/theme" => MenuCommand::with_words(c, THEMES.iter().map(|t| t.name.to_string())),
            "/failover" => {
                let mut words = vec!["add", "remove", "clear"];
                if crate::failover_term::offered() {
                    words.push("setup");
                }
                MenuCommand::with_words(c, words.into_iter().map(String::from))
            }
            "/model" | "/resume" => MenuCommand {
                name: c.to_string(),
                takes_arg: true,
                picker: true,
                ..MenuCommand::default()
            },
            _ => MenuCommand::bare(c),
        })
        .collect()
}

/// One provider's models for `/model`'s picker: its name with the list, or
/// why it did not list.
pub(crate) type Listed = (String, std::result::Result<Vec<String>, String>);

/// `/model`'s choices: `provider:model` for every model listed, sorted,
/// the one in use (`current`, as `/model` takes it) marked; and a note
/// naming each provider that did not list.
fn model_choices(listed: &[Listed], current: &str) -> (Vec<Choice>, Option<String>) {
    let mut values: Vec<String> = listed
        .iter()
        .filter_map(|(name, r)| r.as_ref().ok().map(|m| (name, m)))
        .flat_map(|(name, models)| models.iter().map(move |m| format!("{name}:{m}")))
        .collect();
    values.sort();
    values.dedup();
    let choices = values
        .into_iter()
        .map(|v| Choice {
            label: if v == current {
                format!("{v} (current)")
            } else {
                v.clone()
            },
            value: v,
        })
        .collect();
    let failed: Vec<String> = listed
        .iter()
        .filter_map(|(name, r)| r.as_ref().err().map(|e| format!("{name}: {e}")))
        .collect();
    let note = (!failed.is_empty())
        .then(|| format!("not listed: {} · /providers checks them", failed.join("; ")));
    (choices, note)
}

/// `/resume`'s choices: the newest sessions here but `current`, each
/// picked by its id and shown as `/resume` lists it; and a note for the
/// older ones not shown. `rows` are newest first, `total` counts them all.
fn session_choices(
    rows: &[(Found, dizzi_loop::resume::Outline)],
    current: &str,
    total: usize,
    now: std::time::SystemTime,
) -> (Vec<Choice>, Option<String>) {
    let choices = rows
        .iter()
        .filter(|(f, _)| f.id != current)
        .map(|(f, o)| Choice {
            value: f.id.clone(),
            label: session_row(f, o, now),
        })
        .collect();
    let note = (total > rows.len()).then(|| {
        format!(
            "{} older not shown · /resume <id prefix> takes any",
            total - rows.len()
        )
    });
    (choices, note)
}

/// The choices `/model` and `/resume` open on. Models are listed once, in
/// the background, as the guide lists them; the prompt is never held for
/// a slow host, and the picker says it is still listing. Sessions are read
/// again at each refresh (their outlines kept while their files are
/// unchanged), so one made since is there.
struct Pools {
    /// Off with `--no-complete`, the pickers' ablation.
    on: bool,
    home: PathBuf,
    /// What the providers listed; none while the listing runs.
    listed: Option<Vec<Listed>>,
    pending: Option<thread::JoinHandle<Vec<Listed>>>,
    outlines:
        std::collections::HashMap<PathBuf, (std::time::SystemTime, dizzi_loop::resume::Outline)>,
    sessions: (Vec<Choice>, Option<String>),
}

impl Pools {
    fn new(home: &Path, on: bool) -> Pools {
        let pending = on.then(|| {
            let home = home.to_path_buf();
            thread::spawn(move || list_providers(&home))
        });
        Pools {
            on,
            home: home.to_path_buf(),
            listed: None,
            pending,
            outlines: Default::default(),
            sessions: (Vec::new(), None),
        }
    }

    /// Takes the listing if it has finished; true if it landed now.
    fn poll(&mut self) -> bool {
        if !self.pending.as_ref().is_some_and(|h| h.is_finished()) {
            return false;
        }
        let Some(h) = self.pending.take() else {
            return false;
        };
        self.listed = Some(h.join().unwrap_or_else(|_| {
            vec![("models".into(), Err("the listing thread panicked".into()))]
        }));
        true
    }

    /// Reads this workspace's sessions again. A read that fails is the
    /// picker's note, never an empty picker that looks like no sessions.
    fn reread(&mut self, root: &Path, current: &str) {
        if !self.on {
            return;
        }
        self.sessions = match self.session_rows(root) {
            Ok((rows, total)) => {
                session_choices(&rows, current, total, std::time::SystemTime::now())
            }
            Err(e) => (
                Vec::new(),
                Some(format!("could not read the sessions: {e:#}")),
            ),
        };
    }

    fn session_rows(
        &mut self,
        root: &Path,
    ) -> Result<(Vec<(Found, dizzi_loop::resume::Outline)>, usize)> {
        let all = sessions_in(&self.home.join("sessions"), root)?;
        let mut rows = Vec::new();
        for f in all.iter().take(LISTED) {
            let o = match self.outlines.get(&f.path) {
                Some((m, o)) if *m == f.modified => o.clone(),
                _ => {
                    let text = std::fs::read_to_string(&f.path)
                        .with_context(|| format!("read {}", f.path.display()))?;
                    let o = dizzi_loop::resume::outline(&text);
                    self.outlines
                        .insert(f.path.clone(), (f.modified, o.clone()));
                    o
                }
            };
            rows.push((f.clone(), o));
        }
        Ok((rows, all.len()))
    }

    /// The commands with what has been gathered; `current` is the model
    /// in use, as `/model` takes it.
    fn commands(&self, current: &str) -> Vec<MenuCommand> {
        let mut commands = completions();
        if !self.on {
            return commands;
        }
        for c in &mut commands {
            match c.name.as_str() {
                "/model" => match &self.listed {
                    Some(l) => (c.choices, c.note) = model_choices(l, current),
                    None => c.note = Some("listing your providers' models ...".into()),
                },
                "/resume" => (c.choices, c.note) = self.sessions.clone(),
                _ => {}
            }
        }
        commands
    }
}

/// The model in use, as `/model` takes it.
fn current_model(agent: &Agent) -> String {
    format!(
        "{}:{}",
        agent.settings.provider.name(),
        agent.settings.model
    )
}

/// Sets the prompt's commands from the pools, with the sessions read
/// again and any listing that has landed.
fn refresh_menus(
    t: &mut crate::prompt::Terminal,
    pools: &mut Pools,
    agent: &Agent,
) -> std::io::Result<()> {
    pools.poll();
    pools.reread(&agent.workspace.root, &agent.session_id);
    t.commands(pools.commands(&current_model(agent)))
}

/// Each set-up provider's models, one thread a provider, as the guide
/// checks them. Ollama is asked without a table too, as the guide asks
/// it; one that is not running is left out rather than reported, since
/// nothing was set up to fail.
pub(crate) fn list_providers(home: &Path) -> Vec<Listed> {
    let fail = |e: anyhow::Error| vec![("providers".to_string(), Err(format!("{e:#}")))];
    let found = match dizzi_loop::providers::found(home, dizzi_loop::anthropic::env_key().is_some())
    {
        Ok(f) => f,
        Err(e) => return fail(e),
    };
    let list = match dizzi_loop::setup::configured(
        &found,
        &dizzi_loop::anthropic::base_url(),
        &tilde(home),
    ) {
        Ok(l) => l,
        Err(e) => return fail(e),
    };
    list_configured(home, list)
}

fn list_configured(home: &Path, list: Vec<dizzi_loop::setup::Configured>) -> Vec<Listed> {
    let joins: Vec<_> = list
        .into_iter()
        .filter(|c| c.set_up || c.target.name == dizzi_loop::providers::OLLAMA)
        .map(|c| {
            let home = home.to_path_buf();
            thread::spawn(move || -> Option<Listed> {
                let name = c.target.name.clone();
                let key = match crate::guide_term::key_for(&home, &c) {
                    Ok(k) => k,
                    Err(e) => return Some((name, Err(format!("{e:#}")))),
                };
                match dizzi_loop::providers::list_models(&c.target, key.as_deref()) {
                    Err(_) if !c.set_up => None,
                    r => Some((name, r)),
                }
            })
        })
        .collect();
    joins
        .into_iter()
        .filter_map(|j| {
            j.join().unwrap_or_else(|_| {
                Some(("models".into(), Err("a listing thread panicked".into())))
            })
        })
        .collect()
}

/// `/clear`: the session so far is closed (its cost line is printed) and a
/// brand new one starts in its place, on the same model and settings, with
/// the instruction files read again. On an error the session goes on.
fn clear(agent: &mut Agent, screen: &Screen, home: &Path) -> Result<String> {
    let closed = format!(
        "closed session {} {}",
        agent.session_id,
        session_line(&agent.total, &screen.session(&agent.spent))
    );
    let user = dizzi_loop::instructions::user(
        home,
        &crate::transcript::claude_config_dir()?,
        &dizzi_contracts::paths::user_home()?,
    );
    agent.restart(user)?;
    Ok(format!(
        "{closed}\ndizzi: new session {} · transcript {}",
        agent.session_id,
        tilde(&agent.transcript_path())
    ))
}

/// `/theme [name]`: lists the themes, the current one marked, or picks
/// one. Returns what to tell the human and the theme picked, if it changed.
fn pick_theme(arg: &str, current: &'static Theme) -> Result<(String, Option<&'static Theme>)> {
    if arg.is_empty() {
        let names: Vec<String> = THEMES
            .iter()
            .map(|t| {
                if t.name == current.name {
                    format!("{} (current)", t.name)
                } else {
                    t.name.to_string()
                }
            })
            .collect();
        return Ok((
            format!("themes: {}; /theme name switches", names.join(", ")),
            None,
        ));
    }
    let t = crate::theme::named(arg).map_err(anyhow::Error::msg)?;
    if t.name == current.name {
        return Ok((format!("already theme {}", t.name), None));
    }
    Ok((format!("now theme {}", t.name), Some(t)))
}

/// Records what this session runs with for the next new one. A write that
/// fails is said, and the session goes on.
fn remember(home: &Path, last: &crate::last::Last) {
    if let Err(e) = crate::last::save(home, last) {
        eprintln!("dizzi: could not remember these settings for the next session: {e:#}");
    }
}

/// `/model [provider:model]` and `/effort [level]`: shows the current
/// one, or switches from the next request. Returns what to tell the human.
fn switch(agent: &mut Agent, home: &Path, word: &str, arg: &str) -> Result<String> {
    let now = |a: &Agent, effort: &str| format!("{} · effort {effort}", a.settings.model_label());
    let current = effort_label(&*agent.model(), &agent.settings, false)?;
    if arg.is_empty() {
        return Ok(match word {
            "/model" => format!(
                "{}; /model provider:model switches (anthropic, openai, ollama, or a host in ~/.dizzi/{})",
                now(agent, &current),
                dizzi_loop::providers::FILE
            ),
            _ => format!(
                "{}; /effort {} switches",
                now(agent, &current),
                Effort::ALL.map(|e| e.as_str()).join("|")
            ),
        });
    }
    let (model, settings) = match word {
        "/model" => {
            let (provider, name) = parse_model(arg)?;
            let s = Settings {
                provider,
                model: name,
                ..agent.settings.clone()
            };
            (build_model(home, &s.provider)?, s)
        }
        _ => (
            agent.model(),
            Settings {
                effort: arg.parse()?,
                ..agent.settings.clone()
            },
        ),
    };
    if settings == agent.settings {
        return Ok(format!("already {}", now(agent, &current)));
    }
    switch_to(agent, model, settings, word == "/effort").map_err(|e| {
        if word == "/model" {
            e.context("change /effort first")
        } else {
            e
        }
    })
}

/// Switches the session to `settings` on `model` from the next request, as
/// one `dizzi_settings` entry. An effort the provider has no level for is
/// refused first, as is one `asked` for that it would not send.
fn switch_to(
    agent: &mut Agent,
    model: Arc<dyn Model>,
    settings: Settings,
    asked: bool,
) -> Result<String> {
    let effort = effort_label(&*model, &settings, asked)?;
    let crossed = settings.provider != agent.settings.provider;
    agent.switch(model, settings)?;
    let mut said = format!("now {} · effort {effort}", agent.settings.model_label());
    if crossed {
        said.push_str("; the earlier turns go with it, without the other provider's reasoning");
    }
    Ok(said)
}

/// What a session fails over with (docs/failover.md): the chain read from
/// `failover.toml` each time usage runs out, so `/failover` applies at once.
fn failover_for(home: &Path, review: bool) -> Failover {
    let h = home.to_path_buf();
    let (h1, h2, h3) = (h.clone(), h.clone(), h.clone());
    Failover {
        chain: Box::new(move || failover::load(&h)),
        build: Box::new(move |p| build_model(&h1, p)),
        billing: Box::new(move |p, m| billing(&h2, p, m)),
        review: Box::new(move || {
            if review {
                reviewer_family(&h3)
            } else {
                Review::Off
            }
        }),
        tried: Vec::new(),
    }
}

/// How `model` is paid for. A price that cannot be read counts as
/// metered, the case that needs consent.
pub(crate) fn billing(home: &Path, provider: &Provider, model: &str) -> Billing {
    match dizzi_loop::providers::pricing(home, provider, model) {
        Ok(Pricing::Free) => Billing::Free,
        Ok(Pricing::Plan) => Billing::Plan,
        _ => Billing::Metered,
    }
}

/// The family of the model that reviews this session's turns, as dizzid
/// will pick it: `[review]` in config.toml, `auto` resolved by what is on
/// PATH, and dizzi's own agent without a model on the last model used.
pub(crate) fn reviewer_family(home: &Path) -> Review {
    use dizzid::config::FixerConfig;
    let cfg = match dizzid::config::Config::load(home) {
        Ok(c) => c,
        Err(e) => return Review::Unknown(format!("config.toml does not read: {e:#}")),
    };
    if !cfg.review.enabled {
        return Review::Off;
    }
    let named = |m: &str| match parse_model(m) {
        Ok((p, name)) => Review::Family(failover::family(&p, &name)),
        Err(e) => Review::Unknown(format!("review.reviewer.model: {e:#}")),
    };
    match cfg.review.reviewer.resolve(dizzid::util::on_path) {
        FixerConfig::Claude { .. } => Review::Family(Family::Anthropic),
        FixerConfig::Codex { model: None } => Review::Family(Family::OpenAI),
        FixerConfig::Codex { model: Some(m) } => Review::Family(failover::family(
            &Provider::Chat("codex".into()),
            &m,
        )),
        FixerConfig::Dizzi { model: Some(m) } => named(&m),
        FixerConfig::Dizzi { model: None } => match crate::last::load(home) {
            Ok(l) => match l.settings() {
                Ok(s) => Review::Family(failover::family(&s.provider, &s.model)),
                Err(e) => Review::Unknown(format!("{e:#}")),
            },
            Err(e) => Review::Unknown(format!("{e:#}")),
        },
        FixerConfig::Command { .. } => Review::Unknown(
            "review.reviewer is a command; name an agent and model in config.toml, or run with --no-review"
                .into(),
        ),
        FixerConfig::Auto => Review::Unknown("review.reviewer did not resolve".into()),
    }
}

/// `/failover`: lists the fallbacks, or edits `failover.toml` with
/// `add provider:model [metered] [context=N]`, `remove N|provider:model`
/// or `clear`. Returns what to tell the human.
fn failover_command(session: Option<&Failover>, home: &Path, arg: &str) -> Result<String> {
    let mut chain = failover::load(home)?;
    let (verb, rest) = arg
        .split_once(char::is_whitespace)
        .map_or((arg, ""), |(v, r)| (v, r.trim()));
    let said = match verb {
        "" => return Ok(failover_listing(session, home, &chain)),
        "add" => {
            let e = failover::Entry::parse_args(rest)?;
            if let Some(i) = chain.iter().position(|c| c.model == e.model) {
                anyhow::bail!("{} is already fallback {}", e.model, i + 1);
            }
            let (provider, _) = parse_model(&e.model)?;
            build_model(home, &provider)
                .with_context(|| format!("{} cannot be a fallback", e.model))?;
            chain.push(e.clone());
            format!("fallback {}: {}", chain.len(), e.describe())
        }
        "remove" => {
            let i = match rest.parse::<usize>() {
                Ok(n) if (1..=chain.len()).contains(&n) => n - 1,
                Ok(n) => anyhow::bail!("there is no fallback {n}; /failover lists them"),
                Err(_) => {
                    let m = failover::Entry::parse_args(rest)?.model;
                    chain
                        .iter()
                        .position(|c| c.model == m)
                        .with_context(|| format!("{m} is not a fallback; /failover lists them"))?
                }
            };
            format!("removed fallback {}: {}", i + 1, chain.remove(i).model)
        }
        "clear" if rest.is_empty() => {
            chain.clear();
            "no fallbacks: when usage runs out, the turn stops and says so".into()
        }
        _ => anyhow::bail!(
            "{arg:?}: /failover takes add provider:model [metered] [context=N], remove N, or clear"
        ),
    };
    failover::save(home, &chain)?;
    Ok(match session {
        Some(_) => said,
        None => format!("{said}; this session runs with --no-failover, so new sessions use it"),
    })
}

/// Opens failover setup over the session (`failover_term.rs`): from
/// `/failover setup`, or from the run-out stop (`ran_out`). What went wrong
/// is said; the session goes on either way.
fn failover_setup(agent: &Agent, home: &Path, paint: Option<Palette>, review: bool, ran_out: bool) {
    let s = agent.settings.clone();
    let session = crate::failover_wizard::Session {
        billing: billing(home, &s.provider, &s.model),
        context: agent.ledger().context_tokens,
        tried: agent
            .failover
            .as_ref()
            .map_or(Vec::new(), |f| f.tried.clone()),
        ran_out: ran_out.then(|| s.model_label()),
        file: tilde(&failover::path(home)),
        settings: s,
    };
    match crate::failover_term::run(home, paint, session, review) {
        Ok(true) if agent.failover.is_none() => {
            eprintln!("dizzi: this session runs with --no-failover, so new sessions use the chain")
        }
        Ok(_) => {}
        Err(e) => eprintln!("dizzi: failover setup stopped: {e:#}"),
    }
}

/// `/failover` alone: the chain, where it lives, and what would stop a
/// fallback that depends on the session rather than the model.
fn failover_listing(session: Option<&Failover>, home: &Path, chain: &[failover::Entry]) -> String {
    let file = tilde(&failover::path(home));
    let mut out = if chain.is_empty() {
        format!("no fallbacks ({file}): when usage runs out, the turn stops and says so")
    } else {
        let list: Vec<String> = chain
            .iter()
            .enumerate()
            .map(|(i, e)| format!("{} {}", i + 1, e.describe()))
            .collect();
        format!("fallbacks, in order ({file}): {}", list.join(", "))
    };
    match session {
        None => {
            out.push_str("\nthis session runs with --no-failover: usage running out stops the turn")
        }
        Some(f) => {
            match (f.review)() {
                Review::Off => {}
                Review::Family(fam) => out.push_str(&format!(
                    "\nthe reviewer is {fam}: a fallback in that family is skipped while review is on"
                )),
                Review::Unknown(why) => out.push_str(&format!(
                    "\nno fallback is taken while review is on: the reviewer's family is unknown ({why})"
                )),
            }
            if !f.tried.is_empty() {
                out.push_str(&format!("\nran out this session: {}", f.tried.join(", ")));
            }
        }
    }
    out.push_str("\n/failover add provider:model [metered] [context=N] · remove N · clear");
    if crate::failover_term::offered() {
        out.push_str(" · setup");
    }
    out
}

/// `/providers`: the guide over the session. A model picked there is
/// switched to as `/model` would; returns what to tell the human, if
/// anything changed the session.
fn providers_here(
    agent: &mut Agent,
    home: &Path,
    paint: Option<Palette>,
) -> Result<Option<String>> {
    let current = Some((
        agent.settings.provider.name().to_string(),
        agent.settings.model.clone(),
    ));
    let Some(p) = crate::guide_term::manage(home, paint, current, agent.settings.effort, true)?
    else {
        return Ok(None);
    };
    let (provider, name) = parse_model(&p.model)?;
    let settings = Settings {
        provider,
        model: name,
        effort: p.effort.unwrap_or(agent.settings.effort),
        ..agent.settings.clone()
    };
    if settings == agent.settings {
        return Ok(Some(format!("already {}", settings.model_label())));
    }
    let model = build_model(home, &settings.provider)?;
    switch_to(agent, model, settings, false).map(Some)
}

/// `dizzi providers`: the guide outside a session. A model picked there is
/// where new sessions start.
pub fn providers(home: &Path) -> Result<u8> {
    if !crate::guide_term::interactive() {
        anyhow::bail!("dizzi providers is a guide: run it in a terminal");
    }
    let mut last = crate::last::load(home)?;
    let last_theme = match last.theme.as_deref().map(crate::theme::named) {
        Some(Err(e)) => {
            eprintln!("dizzi: {}: {e}; using the default", crate::last::FILE);
            None
        }
        Some(Ok(t)) => Some(t),
        None => None,
    };
    let theme = theme(None, last_theme)?;
    let paint = paint(theme);
    let fresh = last.settings()?;
    let current = Some((fresh.provider.name().to_string(), fresh.model.clone()));
    let nothing = dizzi_loop::providers::found(home, dizzi_loop::anthropic::env_key().is_some())?
        .nothing_set_up();
    let picked = if nothing {
        crate::guide_term::first_run(home, paint, current, fresh.effort)?
    } else {
        crate::guide_term::manage(home, paint, current, fresh.effort, false)?
    };
    if let Some(p) = picked {
        let (provider, model) = parse_model(&p.model)?;
        let s = Settings {
            provider,
            model,
            effort: p.effort.unwrap_or(fresh.effort),
            ..fresh
        };
        last = last.with_settings(&s);
        crate::last::save(home, &last)?;
        eprintln!("dizzi: new sessions start on {}", s.model_label());
    }
    Ok(0)
}

pub fn run(args: RunArgs, home: &Path, socket: PathBuf) -> Result<u8> {
    let cwd = std::env::current_dir().context("current directory")?;
    let mut workspace = Workspace::new(&workspace_root(&cwd), args.sandbox)?
        .with_access(args.read_only, &args.add_dirs)?;
    let mut last = crate::last::load(home).unwrap_or_else(|e| {
        eprintln!("dizzi: {e:#}; starting from the defaults, and it is written over");
        crate::last::Last::default()
    });
    let last_theme = match last.theme.as_deref().map(crate::theme::named) {
        Some(Err(e)) => {
            eprintln!("dizzi: {}: {e}; using the default", crate::last::FILE);
            None
        }
        Some(Ok(t)) => Some(t),
        None => None,
    };
    let fresh = last.settings().unwrap_or_else(|e| {
        eprintln!("dizzi: {e:#}; starting from the default model and effort");
        Settings::default()
    });
    let theme = theme(args.theme.as_deref(), last_theme)?;
    let mut paint = paint(theme);
    let ui = crate::gutter::ui(
        args.ui.as_deref(),
        std::env::var("DIZZI_UI").ok().as_deref(),
    )
    .map_err(anyhow::Error::msg)?;
    let screen = Screen {
        focus: (std::io::stdout().is_terminal() && !args.plain)
            .then(|| Focus::new(workspace.live.clone(), paint, args.spill, ui)),
        ui,
        tty: None,
        home: home.to_path_buf(),
    };
    let screen = Screen {
        tty: (screen.focus.is_some() && std::io::stdin().is_terminal()).then(Tty::default),
        ..screen
    };
    // An ephemeral run's transcript lives in a directory removed when the
    // run ends, so it never shows among the sessions to resume.
    let scratch = if args.ephemeral {
        Some(tempfile::tempdir().context("a directory for the ephemeral transcript")?)
    } else {
        None
    };
    let sessions = scratch
        .as_ref()
        .map_or_else(|| home.join("sessions"), |d| d.path().to_path_buf());
    let resumed = match &args.resume {
        None => None,
        Some(id) => {
            let id = if id.is_empty() {
                newest_session(&sessions, &workspace.root)?
            } else {
                id.clone()
            };
            let path = sessions.join(format!("{id}.jsonl"));
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("read {}", path.display()))?;
            Some(
                dizzi_loop::resume::replay(&text)
                    .with_context(|| format!("resume {}", path.display()))?,
            )
        }
    };
    // Whether a flag named the model, kept before `settings_for` takes it.
    let model_flag = args.model.is_some();
    let settings = settings_for(
        resumed.as_ref().map(|r| &r.settings),
        &fresh,
        args.model,
        args.effort,
        args.max_tokens,
        args.web,
    )?;
    let (settings, model) = match build_model(home, &settings.provider) {
        Ok(m) => (settings, m),
        Err(e) => {
            let e = e.context(format!(
                "model {} (--model picks another; the last one used is in {})",
                settings.model_label(),
                tilde(&crate::last::path(home))
            ));
            // A first run, with nothing set up, at a terminal: the guide
            // instead of the error. Anywhere else, the error.
            let offer = args.prompt.is_none()
                && !args.plain
                && crate::guide_term::offered()
                && crate::guide_term::interactive()
                && dizzi_loop::providers::found(home, dizzi_loop::anthropic::env_key().is_some())?
                    .nothing_set_up();
            if !offer {
                return Err(e);
            }
            let current = Some((settings.provider.name().to_string(), settings.model.clone()));
            let Some(picked) = crate::guide_term::first_run(home, paint, current, settings.effort)?
            else {
                return Err(e);
            };
            // The model picked, unless a flag or a resumed session named one.
            let settings = if !model_flag && resumed.is_none() {
                let (provider, model) = parse_model(&picked.model)?;
                let base = Settings {
                    provider,
                    model,
                    effort: picked.effort.unwrap_or(settings.effort),
                    ..fresh.clone()
                };
                settings_for(None, &base, None, args.effort, args.max_tokens, args.web)?
            } else {
                settings
            };
            let model = build_model(home, &settings.provider).with_context(|| {
                format!(
                    "model {} (--model picks another; the last one used is in {})",
                    settings.model_label(),
                    tilde(&crate::last::path(home))
                )
            })?;
            (settings, model)
        }
    };
    // Refused here, before the session starts, rather than at the first
    // request.
    let effort = effort_label(&*model, &settings, args.effort.is_some())?;
    let harness: Arc<dyn Harness> = if args.daemon {
        if let Err(e) = crate::autostart::ensure(home) {
            eprintln!("dizzi: {e:#}");
        }
        Arc::new(Daemon::new(DaemonClient::new(socket)))
    } else {
        Arc::new(Detached)
    };
    let out: Box<dyn View> = match &screen.focus {
        Some(f) => f.view(),
        None => Box::new(Plain::new(Box::new(std::io::stdout()))),
    };
    let (mcp, mut started) = start_mcp(
        home,
        &workspace.root,
        resumed.as_ref().map(|r| &r.mcp),
        args.mcp,
    )?;
    workspace.mcp = mcp;
    let mut agent = match resumed {
        None => {
            let user = dizzi_loop::instructions::user(
                home,
                &crate::transcript::claude_config_dir()?,
                &dizzi_contracts::paths::user_home()?,
            );
            Agent::new(model, harness, workspace, settings, user, &sessions, out)?
        }
        Some(r) => {
            let note = resumed_note(&r);
            let recorded = r.settings.clone();
            let mut a = Agent::resume(model.clone(), harness, workspace, r, &sessions, out)?;
            if settings != recorded {
                a.switch(model, settings)?;
            }
            eprintln!("{note}");
            a
        }
    };
    if !args.ephemeral {
        last.theme = Some(theme.name.to_string());
        last = last.with_settings(&agent.settings);
        remember(home, &last);
    }
    agent.header = args.header;
    agent.gating = args.gating;
    agent.nap_at = args.nap_at;
    // Listed by /ps and `dizzi ps` in every session; without it this one is
    // invisible there, which is said rather than hidden.
    match dizzi_loop::live::Handle::register(
        home,
        &agent.session_id,
        &agent.workspace.root,
        &agent.settings.model,
    ) {
        Ok(h) => agent.workspace.registry = Some(Arc::new(h)),
        Err(e) => eprintln!("dizzi: /ps will not list this session: {e:#}"),
    }
    if args.failover {
        // A chain that does not read stops the run here, not when usage
        // runs out.
        failover::load(home).context("fix it, or run with --no-failover")?;
        agent.failover = Some(failover_for(home, args.review));
    }
    let nap = args.nap_at.map_or("off".to_string(), |n| {
        if n % 1000 == 0 {
            format!("at {}k", n / 1000)
        } else {
            format!("at {n}")
        }
    });
    let web = if agent.settings.web {
        "on".to_string()
    } else if args.web && !agent.settings.caps().web {
        format!("off (not on {})", agent.settings.model_label())
    } else {
        "off".to_string()
    };
    let banner = Line::new()
        .push(Style::Accent, "[-_-]")
        .push(Style::Dim, "ᶻ")
        .push(
            Style::Bold,
            format!("  dizzi {}", env!("CARGO_PKG_VERSION")),
        )
        .push(
            Style::Dim,
            format!(
                " · {} · effort {} · sandbox {}",
                agent.settings.model_label(),
                effort,
                match (args.sandbox, args.read_only) {
                    (_, true) => "read-only",
                    (true, false) => "on",
                    (false, false) => "OFF",
                },
            ),
        );
    let place = Line::new().push(
        Style::Faint,
        format!(
            "{} · transcript {}",
            tilde(&agent.workspace.root),
            tilde(&agent.transcript_path())
        ),
    );
    let details = Line::new().push(
        Style::Faint,
        format!(
            "header {} · gating {} · spill {} · nap {nap} · web {web} · theme {}",
            if args.header { "on" } else { "off" },
            if args.gating { "on" } else { "off" },
            if args.spill { "on" } else { "off" },
            theme.name,
        ),
    );
    let instructions = Line::new().push(
        Style::Faint,
        format!(
            "instructions: {}",
            instructions_line(&agent.instructions, args.resume.is_some())
        ),
    );
    let styled = paint.filter(|_| std::io::stderr().is_terminal());
    let gutter = screen.focus.is_some() && screen.ui == Ui::Gutter;
    let lines = if gutter {
        // Two lines: what this session runs on, then where it is kept and
        // only the settings that differ from the defaults.
        let sandbox = match (args.sandbox, args.read_only) {
            (_, true) => "read-only",
            (true, false) => "on",
            (false, false) => "OFF",
        };
        let first = vec![
            (Style::Accent, "[-_-]".to_string()),
            (Style::Dim, "ᶻ".to_string()),
            (Style::Bold, format!(" dizzi {}", env!("CARGO_PKG_VERSION"))),
            (
                Style::Dim,
                format!(
                    "  {} · effort {effort} · sandbox {sandbox}",
                    agent.settings.model_label()
                ),
            ),
            (Style::Faint, format!(" · {}", tilde(&agent.workspace.root))),
        ];
        let id: String = agent
            .transcript_path()
            .file_stem()
            .map(|s| s.to_string_lossy().chars().take(8).collect())
            .unwrap_or_default();
        let mut second = vec![
            format!(
                "instructions: {}",
                instructions_line(&agent.instructions, args.resume.is_some())
            ),
            format!("transcript {id}"),
        ];
        second.extend(changed_settings(
            (args.header, args.gating, args.nap_at),
            &nap,
            &web,
            &agent,
            theme,
        ));
        second.push("ctrl-c interrupts · / commands".to_string());
        let width = crossterm::terminal::size().map_or(80, |(w, _)| w as usize);
        crate::gutter::banner(&first, &second.join(" · "), width)
    } else {
        vec![banner, place, details, instructions]
    };
    for l in lines {
        eprintln!("{}", l.render(styled));
    }
    if let Some(m) = mcp_line(&started, args.mcp) {
        eprintln!("{}", Line::new().push(Style::Faint, m).render(styled));
    }

    // Ctrl-C interrupts the turn; a second one before the turn has stopped
    // (a command that ignores it) exits.
    let flag = agent.workspace.interrupt.flag();
    if screen.focus.is_some() {
        // The live box hid the cursor and the turn quieted the terminal;
        // the exit puts both back.
        let tty = screen.tty.clone().unwrap_or_default();
        let mut signals =
            signal_hook::iterator::Signals::new([SIGINT]).context("install the Ctrl-C handler")?;
        thread::spawn(move || {
            for _ in signals.forever() {
                if flag.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    let _ = tty.restore();
                    eprintln!();
                    std::process::exit(130);
                }
            }
        });
    } else {
        signal_hook::flag::register_conditional_shutdown(SIGINT, 130, flag.clone())
            .context("install the Ctrl-C handler")?;
        signal_hook::flag::register(SIGINT, flag).context("install the Ctrl-C handler")?;
    }
    // /ps in another session ends this one with SIGTERM: put the terminal
    // back and remove the record before going.
    {
        let tty = screen.tty.clone();
        let record = agent
            .workspace
            .registry
            .as_ref()
            .map(|h| h.path().to_owned());
        let mut signals = signal_hook::iterator::Signals::new([SIGTERM, SIGHUP])
            .context("install the SIGTERM handler")?;
        thread::spawn(move || {
            if let Some(sig) = signals.forever().next() {
                if let Some(t) = &tty {
                    let _ = t.restore();
                }
                let _ = crossterm::terminal::disable_raw_mode();
                if let Some(p) = &record {
                    let _ = std::fs::remove_file(p);
                }
                if sig == SIGTERM {
                    eprintln!("\r\ndizzi: this session was ended (SIGTERM, likely /ps in another session)\r");
                }
                std::process::exit(128 + sig);
            }
        });
    }

    if let Some(p) = args.prompt {
        let (mut end, _) = run_turn(&screen, &mut agent, &p, Origin::Human)?;
        if end.stop_reason == "interrupted" {
            return Ok(130);
        }
        let first = end.stop_reason.clone();
        // The answer the prompt was asked for: the first turn's, before any
        // review wake continues the session.
        if let Some(path) = &args.output {
            std::fs::write(path, &end.text)
                .with_context(|| format!("write the answer to {}", path.display()))?;
        }
        // Every turn goes to review: dizzid reviews the human's turns and
        // links a woken one to the review that woke it.
        let mut origin = Origin::Human;
        if args.review {
            // dizzid never reviews a fix turn, so this ends after one wake;
            // the bound is a second guard.
            for _ in 0..MAX_WAKES {
                let req = agent.review_request(&end, &origin);
                let Some(w) = agent.harness().review(&req) else {
                    break;
                };
                eprintln!("dizzi review: a second model found something; continuing");
                end = run_turn(&screen, &mut agent, &w, Origin::Review)?.0;
                origin = Origin::Review;
            }
        }
        return Ok(if first == "refusal" { 3 } else { 0 });
    }

    if !gutter {
        eprintln!(
            "{}",
            Line::new()
                .push(Style::Faint, HELP)
                .render(paint.filter(|_| std::io::stderr().is_terminal()))
        );
    }
    let (tx, rx) = mpsc::channel::<Input>();
    let breathe_forever =
        crate::mascot::breathe_forever(std::env::var("DIZZI_BREATH").ok().as_deref())
            .map_err(anyhow::Error::msg)?;
    // At a terminal, the line editor reads the prompt; otherwise (a pipe, a
    // script) each line is one prompt.
    let mut term = std::io::stdin().is_terminal().then(|| {
        let mut t = crate::prompt::Terminal::default();
        t.label = label(&agent, &screen);
        t.breathe_forever = breathe_forever;
        if screen.focus.is_some() {
            t.face = Face::Idle.glyph();
            t.paint = paint;
            t.gutter = screen.ui == Ui::Gutter;
        }
        t
    });
    if term.is_none() {
        let stdin_tx = tx.clone();
        thread::spawn(move || {
            for line in std::io::stdin().lock().lines() {
                match line {
                    Ok(l) => {
                        if stdin_tx.send(Input::Line(l)).is_err() {
                            return;
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = stdin_tx.send(Input::Eof);
        });
    }
    let interrupt = agent.workspace.interrupt.clone();
    let idle_interrupt = || {
        let raised = interrupt.raised();
        interrupt.clear();
        raised
    };
    let mut current_theme = theme;
    let mut prompted = false;
    let mut last_idle_interrupt: Option<Instant> = None;
    // The pickers' choices, gathered only at a terminal: refreshed after
    // anything that changes them (a turn, a new or resumed session, a
    // switch), and as soon as the providers' listing lands.
    let mut pools = Pools::new(home, args.complete && term.is_some());
    if let Some(t) = term.as_mut() {
        refresh_menus(t, &mut pools, &agent)?;
    }
    loop {
        let input = match term.as_mut() {
            Some(t) => {
                t.begin()?;
                match rx.try_recv() {
                    Ok(wake) => {
                        // The message being typed is drawn again after the
                        // wake's turn.
                        t.set_aside()?;
                        wake
                    }
                    Err(_) => match t.read(Duration::from_millis(100))? {
                        Read::Submit(s) => Input::Line(s),
                        Read::Eof => Input::Eof,
                        Read::Interrupt => Input::Interrupt,
                        Read::Idle if idle_interrupt() => Input::Interrupt,
                        Read::Idle => {
                            if pools.poll() {
                                t.commands(pools.commands(&current_model(&agent)))?;
                            }
                            continue;
                        }
                    },
                }
            }
            None => {
                if !prompted {
                    eprint!("\n› ");
                    let _ = std::io::stderr().flush();
                    prompted = true;
                }
                match rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(i) => i,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) if idle_interrupt() => Input::Interrupt,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                }
            }
        };
        prompted = false;
        let (text, origin) = match input {
            Input::Interrupt => {
                if last_idle_interrupt.is_some_and(|t| t.elapsed() < QUIT_WINDOW) {
                    break;
                }
                last_idle_interrupt = Some(Instant::now());
                match term.as_mut() {
                    Some(t) => t.note("(Ctrl-C again to quit)")?,
                    None => eprint!("\n(Ctrl-C again to quit)"),
                }
                continue;
            }
            Input::Eof => break,
            Input::Line(l) if command(&l).is_some_and(|(w, _)| w == "/exit") => break,
            Input::Line(l) if command(&l).is_some_and(|(w, _)| w == "/clear" || w == "/new") => {
                match clear(&mut agent, &screen, home) {
                    Ok(said) => eprintln!("dizzi: {said}"),
                    Err(e) => eprintln!(
                        "dizzi: could not start a new session, so this one goes on: {e:#}"
                    ),
                }
                if let Some(t) = term.as_mut() {
                    if !t.face.is_empty() {
                        t.face = Face::Idle.glyph();
                    }
                    refresh_menus(t, &mut pools, &agent)?;
                }
                continue;
            }
            Input::Line(l) if command(&l).is_some_and(|(w, _)| w == "/resume") => {
                let (_, arg) = command(&l).unwrap_or_default();
                match resume_here(&mut agent, &screen, home, arg, args.web) {
                    Ok(said) => {
                        last = last.with_settings(&agent.settings);
                        remember(home, &last);
                        eprintln!("dizzi: {said}");
                    }
                    Err(e) if arg.is_empty() => eprintln!("dizzi: {e:#}"),
                    Err(e) => eprintln!("dizzi: could not resume, so this session goes on: {e:#}"),
                }
                if let Some(t) = term.as_mut() {
                    t.label = label(&agent, &screen);
                    if !t.face.is_empty() {
                        t.face = Face::Idle.glyph();
                    }
                    refresh_menus(t, &mut pools, &agent)?;
                }
                continue;
            }
            Input::Line(l) if command(&l).is_some_and(|(w, _)| w == "/theme") => {
                let (_, arg) = command(&l).unwrap_or_default();
                match pick_theme(arg, current_theme) {
                    Ok((said, None)) => eprintln!("dizzi: {said}"),
                    Ok((said, Some(t))) => {
                        current_theme = t;
                        if let Some(p) = paint.as_mut() {
                            p.theme = t;
                        }
                        if let Some(f) = &screen.focus {
                            f.set_paint(paint);
                        }
                        if let Some(t) = term.as_mut().filter(|t| t.paint.is_some()) {
                            t.paint = paint;
                        }
                        last.theme = Some(t.name.to_string());
                        remember(home, &last);
                        eprintln!("dizzi: {said}");
                    }
                    Err(e) => eprintln!("dizzi: {e:#}"),
                }
                continue;
            }
            Input::Line(l)
                if command(&l).is_some_and(|(w, a)| w == "/failover" && a == "setup")
                    && crate::failover_term::offered() =>
            {
                match term.as_ref() {
                    None => eprintln!(
                        "dizzi: /failover setup is a wizard and needs a terminal; /failover add provider:model works anywhere"
                    ),
                    Some(_) => failover_setup(&agent, home, paint, args.review, false),
                }
                continue;
            }
            Input::Line(l) if command(&l).is_some_and(|(w, _)| w == "/failover") => {
                let (_, arg) = command(&l).unwrap_or_default();
                match failover_command(agent.failover.as_ref(), home, arg) {
                    Ok(said) => eprintln!("dizzi: {said}"),
                    Err(e) => eprintln!("dizzi: {e:#}"),
                }
                continue;
            }
            Input::Line(l) if command(&l).is_some_and(|(w, _)| w == "/mcp") => {
                if !args.mcp || agent.workspace.read_only {
                    eprintln!("dizzi: /mcp is off with --no-mcp or --read-only");
                } else if term.is_none() {
                    eprintln!(
                        "dizzi: /mcp needs a terminal; use dizzi mcp list or dizzi mcp check"
                    );
                } else if let Err(e) =
                    crate::mcp::manager::manage(&mut agent, home, &mut started, paint)
                {
                    eprintln!("dizzi: /mcp: {e:#}");
                }
                continue;
            }
            Input::Line(l) if command(&l).is_some_and(|(w, _)| w == "/ps") => {
                let r = if term.is_some() {
                    crate::ps::view(home, paint)
                } else {
                    crate::ps::print(home)
                };
                if let Err(e) = r {
                    eprintln!("dizzi: /ps: {e:#}");
                }
                continue;
            }
            Input::Line(l) if command(&l).is_some_and(|(w, _)| w == "/providers") => {
                match term.as_mut() {
                    None => eprintln!(
                        "dizzi: /providers is a guide and needs a terminal; run `dizzi providers` in one"
                    ),
                    Some(t) => {
                        match providers_here(&mut agent, home, paint) {
                            Ok(Some(said)) => {
                                last = last.with_settings(&agent.settings);
                                remember(home, &last);
                                eprintln!("dizzi: {said}");
                            }
                            Ok(None) => {}
                            Err(e) => eprintln!("dizzi: {e:#}"),
                        }
                        t.label = label(&agent, &screen);
                        refresh_menus(t, &mut pools, &agent)?;
                    }
                }
                continue;
            }
            Input::Line(l) if command(&l).is_some() => {
                let (word, arg) = command(&l).unwrap_or_default();
                match switch(&mut agent, home, word, arg) {
                    Ok(said) => {
                        last = last.with_settings(&agent.settings);
                        remember(home, &last);
                        eprintln!("dizzi: {said}");
                    }
                    Err(e) => eprintln!("dizzi: {e:#}"),
                }
                if let Some(t) = term.as_mut() {
                    t.label = label(&agent, &screen);
                    refresh_menus(t, &mut pools, &agent)?;
                }
                continue;
            }
            Input::Line(l) if l.trim().is_empty() => continue,
            Input::Line(l) => (l, Origin::Human),
            Input::Wake { session, .. } if session != agent.session_id => {
                eprintln!("\ndizzi review: findings for a cleared session were dropped");
                continue;
            }
            Input::Wake { text, .. } => {
                eprintln!("\ndizzi review: a second model found something; continuing");
                (text, Origin::Review)
            }
        };
        let end: TurnEnd = match run_turn(&screen, &mut agent, &text, origin.clone()) {
            Ok((e, face)) => {
                if let Some(t) = term.as_mut().filter(|t| !t.face.is_empty()) {
                    t.face = face.glyph();
                    // The gutter view's label carries the context and cost,
                    // which the turn just changed.
                    t.label = label(&agent, &screen);
                }
                e
            }
            Err(e) => {
                eprintln!("dizzi: the turn failed: {e:#}");
                // Usage ran out and no fallback passed: at a terminal, the
                // stop offers to set a chain up (never under -p, which
                // returned above).
                if term.is_some()
                    && agent.failover.is_some()
                    && crate::failover_term::offered()
                    && e.chain().any(|c| c.is::<failover::Exhausted>())
                {
                    failover_setup(&agent, home, paint, args.review, true);
                }
                continue;
            }
        };
        if let Some(t) = term.as_mut() {
            refresh_menus(t, &mut pools, &agent)?;
        }
        // An interrupted turn is the human steering, not one to review.
        if args.review && end.stop_reason != "interrupted" {
            let harness = agent.harness();
            let req = agent.review_request(&end, &origin);
            let tx = tx.clone();
            let session = agent.session_id.clone();
            thread::spawn(move || {
                if let Some(text) = harness.review(&req) {
                    let _ = tx.send(Input::Wake { session, text });
                }
            });
        }
    }
    // Hand the terminal back before the last line.
    drop(term);
    let last = session_line(&agent.total, &screen.session(&agent.spent));
    if screen.focus.is_some() {
        let l = Line::new()
            .push(Style::Accent, DOZING)
            .push(Style::Dim, format!(" {last}"));
        eprintln!("{}", l.render(paint));
    } else {
        eprintln!("{last}");
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failover_listing_uses_only_the_chatgpt_access_token() {
        use dizzi_loop::{chatgpt, providers, setup};
        use std::io::{BufRead, BufReader, Write};
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let token = format!("access{}", std::process::id());
        let credentials = chatgpt::Credentials {
            access_token: Some(token.clone()),
            refresh_token: Some(format!("refresh{}", std::process::id())),
            expires_at: Some(u64::MAX),
            scopes: vec![chatgpt::PLAN_SCOPE.into()],
            ..Default::default()
        };
        std::fs::write(
            chatgpt::key_path(home),
            serde_json::to_string_pretty(&credentials).unwrap(),
        )
        .unwrap();
        let found = providers::found(home, false).unwrap();
        let mut plan = setup::configured(&found, "", "~")
            .unwrap()
            .into_iter()
            .find(|c| c.target.key == setup::KeyNeed::SignIn)
            .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        plan.target.base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let headers: Vec<_> = BufReader::new(&stream)
                .lines()
                .map(Result::unwrap)
                .take_while(|l| !l.is_empty())
                .collect();
            let body = r#"{"models":[{"slug":"m1","visibility":"list"}]}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            headers
        });
        let listed = list_configured(home, vec![plan]);
        assert_eq!(listed[0].1.as_ref().unwrap(), &["m1"]);
        assert!(server
            .join()
            .unwrap()
            .iter()
            .any(|h| h.eq_ignore_ascii_case(&format!("authorization: Bearer {token}"))));
    }

    #[test]
    fn the_cost_line_shows_tokens_and_dollars() {
        let u = Usage {
            input: 1500,
            output: 200,
            cache_read: 12_000,
            cache_write: 0,
            cache_write_1h: 0,
            web_searches: 0,
            unreported: false,
        };
        assert_eq!(dollars(&u, &Pricing::Plan), "ChatGPT plan");
        let spent = |p: Provider| Spent {
            provider: p,
            model: "m".into(),
            usage: Usage {
                input: 1_000_000,
                ..Usage::default()
            },
        };
        let price = |p: &Provider, m: &str| match p {
            Provider::ChatGPT => Pricing::Plan,
            _ => Pricing::Anthropic(m.into()),
        };
        assert_eq!(
            session_dollars(&[spent(Provider::ChatGPT)], &price),
            "ChatGPT plan",
            "never $0.00 and never unknown"
        );
        let opus = Spent {
            model: "claude-opus-5-5".into(),
            ..spent(Provider::Anthropic)
        };
        assert_eq!(
            session_dollars(&[opus, spent(Provider::ChatGPT)], &price),
            "~$4.00 + ChatGPT plan"
        );
        let line = cost_line(&u, &Pricing::Anthropic("claude-opus-5-5".into()), "~$0.01");
        assert!(
            line.starts_with("[turn: in 1.5k (cache read 12.0k, written 0) out 200 · ~$0.01"),
            "{line}"
        );
        assert!(cost_line(&u, &Pricing::Unknown, "price unknown").contains("price unknown"));
        assert_eq!(gate_line(&GateStats::default()), None);
        let g = GateStats {
            raw: 40_000,
            admitted: 10_000,
            gated_calls: 3,
        };
        assert_eq!(
            gate_line(&g).unwrap(),
            "[tool output: 10000 of 40000 chars admitted (75% held back), 3 calls gated]"
        );
    }

    #[test]
    fn the_session_line_is_not_a_turn() {
        let total = Usage {
            input: 1500,
            output: 200,
            cache_read: 12_000,
            cache_write: 0,
            cache_write_1h: 0,
            web_searches: 0,
            unreported: false,
        };
        assert_eq!(
            session_line(&total, "~$0.01"),
            "[session: in 1.5k (cache read 12.0k, written 0) out 200 · ~$0.01]"
        );
    }

    #[test]
    fn the_cost_line_shows_a_session_total_above_a_dollar() {
        let turn = Usage {
            input: 1500,
            output: 200,
            cache_read: 12_000,
            cache_write: 0,
            cache_write_1h: 0,
            web_searches: 0,
            unreported: false,
        };
        // 0.80 input + 0.60 output + 0.20 cache read + 0.20 cache write.
        let total = Usage {
            input: 200_000,
            output: 30_000,
            cache_read: 1_000_000,
            cache_write: 40_000,
            cache_write_1h: 0,
            web_searches: 0,
            unreported: false,
        };
        let opus = |_: &Provider, m: &str| Pricing::Anthropic(m.to_string());
        let spent = |usage| Spent {
            provider: Provider::Anthropic,
            model: "claude-opus-5-5".into(),
            usage,
        };
        let session = session_dollars(&[spent(total)], &opus);
        let line = cost_line(
            &turn,
            &Pricing::Anthropic("claude-opus-5-5".into()),
            &session,
        );
        assert!(line.contains("· ~$0.01 |"), "{line}");
        assert!(line.ends_with("| session ~$1.80]"), "{line}");
        // A model without a price shows the known part and `+?`.
        let local = Spent {
            provider: Provider::Chat("host".into()),
            model: "m".into(),
            usage: turn,
        };
        let mixed = |_: &Provider, m: &str| {
            if m == "m" {
                Pricing::Unknown
            } else {
                Pricing::Anthropic(m.to_string())
            }
        };
        assert_eq!(
            session_dollars(&[spent(total), local.clone()], &mixed),
            "~$1.80+?"
        );
        assert_eq!(
            session_dollars(std::slice::from_ref(&local), &mixed),
            "price unknown"
        );
        let unreported = Spent {
            usage: Usage {
                unreported: true,
                ..turn
            },
            ..local
        };
        assert_eq!(session_dollars(&[unreported], &mixed), "tokens unreported");
        assert_eq!(session_dollars(&[], &mixed), "~$0.00");
    }

    #[test]
    fn a_resumed_session_keeps_its_settings_unless_given() {
        let recorded = Settings {
            provider: Provider::Anthropic,
            model: "claude-sonnet-5-5".into(),
            effort: Effort::Low,
            max_tokens: 8000,
            web: false,
        };
        // A session that ran without the web tools keeps running without.
        let s = settings_for(
            Some(&recorded),
            &Settings::default(),
            None,
            Some(Effort::Max),
            None,
            true,
        )
        .unwrap();
        assert!(!s.web);
        assert_eq!(
            (s.model.as_str(), s.effort, s.max_tokens),
            ("claude-sonnet-5-5", Effort::Max, 8000)
        );
        for same in ["claude-sonnet-5-5", "anthropic:claude-sonnet-5-5"] {
            assert!(settings_for(
                Some(&recorded),
                &Settings::default(),
                Some(same.into()),
                None,
                None,
                true
            )
            .is_ok());
        }
        let e = settings_for(
            None,
            &Settings::default(),
            Some("Bad Name:m".into()),
            None,
            None,
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("not a provider name"), "{e}");
        // A Chat host: no web tools. Another model on resume is a switch.
        let local = settings_for(
            None,
            &Settings::default(),
            Some("ollama:qwen3:4b".into()),
            None,
            None,
            true,
        )
        .unwrap();
        assert_eq!(local.provider, Provider::Chat("ollama".into()));
        assert!(!local.web);
        let moved = settings_for(
            Some(&local),
            &Settings::default(),
            Some("claude-opus-5-5".into()),
            None,
            None,
            true,
        )
        .unwrap();
        assert_eq!(
            (moved.provider, moved.model.as_str(), moved.web),
            (Provider::Anthropic, "claude-opus-5-5", false)
        );
        assert_eq!(
            settings_for(None, &Settings::default(), None, None, None, true).unwrap(),
            Settings::default()
        );
    }

    #[test]
    fn a_new_session_starts_on_the_last_settings_and_flags_or_a_resumed_one_win() {
        let fresh = Settings {
            model: "claude-last".into(),
            effort: Effort::Low,
            ..Settings::default()
        };
        let s = settings_for(None, &fresh, None, None, None, true).unwrap();
        assert_eq!((s.model.as_str(), s.effort), ("claude-last", Effort::Low));
        let s = settings_for(None, &fresh, None, Some(Effort::Max), None, true).unwrap();
        assert_eq!((s.model.as_str(), s.effort), ("claude-last", Effort::Max));
        let recorded = Settings::default();
        let s = settings_for(Some(&recorded), &fresh, None, None, None, true).unwrap();
        assert_eq!(s, recorded);
    }

    #[test]
    fn theme_lists_marks_the_current_and_switches() {
        let cur = THEMES[0];
        let (said, picked) = pick_theme("", cur).unwrap();
        assert!(picked.is_none());
        assert!(said.contains(&format!("{} (current)", cur.name)), "{said}");
        for t in THEMES {
            assert!(said.contains(t.name), "{said}");
        }
        assert_eq!(pick_theme(cur.name, cur).unwrap().1, None);
        let other = THEMES[1];
        assert_eq!(
            pick_theme(" Nightlight ".trim(), cur).unwrap().1,
            Some(other)
        );
        assert!(pick_theme("neon", cur).is_err());
        assert_eq!(command("/theme ink"), Some(("/theme", "ink")));
    }

    #[test]
    fn a_long_note_wraps_at_spaces_under_its_mark() {
        let note = "dizzi failover: skipped openai:gpt-b would move this free session onto metered billing";
        let rows: Vec<String> = note_rows(note, 40).iter().map(|l| l.render(None)).collect();
        assert!(rows.len() > 1, "{rows:?}");
        assert!(rows[0].starts_with("  !    dizzi failover:"), "{rows:?}");
        for r in &rows[1..] {
            assert!(r.starts_with("       ") && !r.trim().is_empty(), "{rows:?}");
        }
        for r in &rows {
            assert!(r.chars().count() <= 40, "{r:?} is wider than 40");
        }
        // Every word whole: the rows joined give the note back.
        let joined: Vec<&str> = rows
            .iter()
            .flat_map(|r| r.split_whitespace())
            .skip(1)
            .collect();
        assert_eq!(joined.join(" "), note);
        assert_eq!(note_rows("short", 40).len(), 1);
    }

    #[test]
    fn failover_lists_adds_removes_and_clears_the_file() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let session = Failover {
            review: Box::new(|| Review::Family(Family::Anthropic)),
            ..failover_for(h, false)
        };
        let run = |arg: &str| failover_command(Some(&session), h, arg);
        assert!(run("").unwrap().starts_with("no fallbacks"));
        assert_eq!(
            run("add ollama:qwen3 context=32000").unwrap(),
            "fallback 1: ollama:qwen3 · context 32000"
        );
        // A provider with no key is refused, as /model refuses it.
        let e = format!("{:#}", run("add openai:gpt-x metered").unwrap_err());
        assert!(e.contains("openai:gpt-x cannot be a fallback"), "{e}");
        assert!(run("add ollama:qwen3")
            .unwrap_err()
            .to_string()
            .contains("already fallback 1"));
        assert!(run("add ollama:big metered").is_ok());
        let listed = run("").unwrap();
        assert!(
            listed.contains("1 ollama:qwen3 · context 32000, 2 ollama:big · metered"),
            "{listed}"
        );
        assert!(listed.contains("the reviewer is Anthropic"), "{listed}");
        assert_eq!(
            failover::load(h).unwrap().len(),
            2,
            "every edit is written to failover.toml"
        );
        assert!(run("remove 3").is_err());
        assert_eq!(
            run("remove ollama:qwen3").unwrap(),
            "removed fallback 1: ollama:qwen3"
        );
        assert_eq!(run("remove 1").unwrap(), "removed fallback 1: ollama:big");
        assert!(run("add ollama:a").is_ok());
        assert!(run("clear").unwrap().starts_with("no fallbacks"));
        assert!(failover::load(h).unwrap().is_empty());
        assert!(run("reorder").is_err());
        assert!(run("clear all").is_err());
        // With --no-failover the file is still edited, and the human told.
        let said = failover_command(None, h, "add ollama:a").unwrap();
        assert!(said.ends_with("so new sessions use it"), "{said}");
        assert!(failover_command(None, h, "")
            .unwrap()
            .contains("--no-failover"));
    }

    #[test]
    fn the_reviewers_family_follows_dizzids_config() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let with = |toml: &str| {
            std::fs::write(h.join("config.toml"), toml).unwrap();
            reviewer_family(h)
        };
        assert_eq!(with("[review]\nenabled = false\n"), Review::Off);
        assert_eq!(
            with("[review.reviewer]\nkind = \"claude\"\n"),
            Review::Family(Family::Anthropic)
        );
        assert_eq!(
            with("[review.reviewer]\nkind = \"codex\"\n"),
            Review::Family(Family::OpenAI)
        );
        assert_eq!(
            with("[review.reviewer]\nkind = \"dizzi\"\nmodel = \"ollama:qwen3\"\n"),
            Review::Family(Family::Other("qwen3".into()))
        );
        // Dizzi's own agent without a model runs on the last model used.
        std::fs::write(h.join(crate::last::FILE), r#"{"model": "openai:gpt-x"}"#).unwrap();
        assert_eq!(
            with("[review.reviewer]\nkind = \"dizzi\"\n"),
            Review::Family(Family::OpenAI)
        );
        assert!(matches!(
            with("[review.reviewer]\nkind = \"command\"\nargv = [\"x\"]\n"),
            Review::Unknown(_)
        ));
        assert!(matches!(with("[review"), Review::Unknown(_)));
    }

    #[test]
    fn only_the_commands_are_commands() {
        assert_eq!(command("/mcp"), Some(("/mcp", "")));
        assert_eq!(command(" /model "), Some(("/model", "")));
        assert_eq!(
            command("/model openai:gpt-x"),
            Some(("/model", "openai:gpt-x"))
        );
        assert_eq!(command("/effort  low"), Some(("/effort", "low")));
        assert_eq!(command("/exit"), Some(("/exit", "")));
        assert_eq!(command(" /clear"), Some(("/clear", "")));
        assert_eq!(command("/new"), Some(("/new", "")));
        assert_eq!(command("/resume 2"), Some(("/resume", "2")));
        assert_eq!(command("/resumed work"), None);
        assert!(unicode_width::UnicodeWidthStr::width(HELP) <= 80, "{HELP}");
        assert_eq!(command("/clearly a prompt"), None);
        assert_eq!(command("/models"), None);
        assert_eq!(command("/Users/me/a.rs fails to build"), None);
        assert_eq!(command("use /model here"), None);
    }

    #[test]
    fn web_tools_go_where_the_model_has_them_and_stay_as_the_session_ran() {
        let new = |model: &str, web| {
            settings_for(
                None,
                &Settings::default(),
                Some(model.into()),
                None,
                None,
                web,
            )
            .unwrap()
            .web
        };
        assert!(new("claude-opus-5-5", true));
        assert!(!new("claude-opus-5-5", false));
        assert!(!new("claude-haiku-5-5", true));
        let with_web = Settings::default();
        let e = settings_for(
            Some(&with_web),
            &Settings::default(),
            None,
            None,
            None,
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("without them would drop its thinking"), "{e}");
        assert!(
            settings_for(
                Some(&with_web),
                &Settings::default(),
                None,
                None,
                None,
                true
            )
            .unwrap()
            .web
        );
    }

    #[test]
    fn the_newest_session_is_the_newest_in_this_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let line = |id: &str, cwd: &str| {
            format!(
                r#"{{"type":"system","subtype":"dizzi_session","sessionId":"{id}","cwd":"{cwd}"}}"#
            ) + "\n"
        };
        let at = |name: &str, body: String, secs: u64| {
            let p = dir.path().join(name);
            std::fs::write(&p, body).unwrap();
            let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
            std::fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(t)
                .unwrap();
        };
        at("a.jsonl", line("a", "/w"), 100);
        at("b.jsonl", line("b", "/w"), 200);
        at("c.jsonl", line("c", "/other"), 300);
        at("old.jsonl", "{\"type\":\"user\"}\n".into(), 400);
        assert_eq!(newest_session(dir.path(), Path::new("/w")).unwrap(), "b");
        assert!(newest_session(dir.path(), Path::new("/none")).is_err());
        assert!(newest_session(&dir.path().join("missing"), Path::new("/w")).is_err());
    }

    #[test]
    fn model_choices_are_every_listed_model_with_the_current_marked_and_failures_noted() {
        let listed: Vec<Listed> = vec![
            ("ollama".into(), Ok(vec!["qwen3:4b".into()])),
            (
                "anthropic".into(),
                Ok(vec!["claude-b".into(), "claude-a".into()]),
            ),
            ("openai".into(), Err("refused the key: 401".into())),
        ];
        let (c, note) = model_choices(&listed, "anthropic:claude-b");
        let values: Vec<&str> = c.iter().map(|c| c.value.as_str()).collect();
        assert_eq!(
            values,
            [
                "anthropic:claude-a",
                "anthropic:claude-b",
                "ollama:qwen3:4b"
            ]
        );
        assert_eq!(c[1].label, "anthropic:claude-b (current)");
        assert_eq!(c[0].label, "anthropic:claude-a");
        let note = note.unwrap();
        assert!(note.contains("openai: refused the key: 401"), "{note}");
        // Every value is one /model takes.
        for v in values {
            assert!(parse_model(v).is_ok(), "{v}");
        }
        assert_eq!(model_choices(&[], "x:y"), (Vec::new(), None));
    }

    #[test]
    fn session_choices_pick_by_id_show_the_listing_row_and_skip_this_session() {
        let now = std::time::SystemTime::now();
        let outline = |n: usize, p: &str| dizzi_loop::resume::Outline {
            prompts: n,
            first_prompt: Some(p.into()),
        };
        let rows = vec![
            (
                found("aaaa1111-new", 120, now),
                outline(3, "fix the parser"),
            ),
            (found("bbbb2222-here", 60, now), outline(1, "this one")),
            (
                found("cccc3333-old", 3 * 86400, now),
                outline(1, "add a test"),
            ),
        ];
        let (c, note) = session_choices(&rows, "bbbb2222-here", 3, now);
        let values: Vec<&str> = c.iter().map(|c| c.value.as_str()).collect();
        assert_eq!(values, ["aaaa1111-new", "cccc3333-old"]);
        assert_eq!(
            c[0].label,
            "   2m ago  aaaa1111   3 prompts  \"fix the parser\""
        );
        assert!(
            c[1].label.starts_with("   3d ago  cccc3333"),
            "{}",
            c[1].label
        );
        assert_eq!(note, None);
        // Older sessions than the rows are said, not dropped silently.
        let (_, note) = session_choices(&rows, "z", 15, now);
        assert_eq!(
            note.as_deref(),
            Some("12 older not shown · /resume <id prefix> takes any")
        );
    }

    fn found(id: &str, secs_ago: u64, now: std::time::SystemTime) -> Found {
        Found {
            id: id.into(),
            path: PathBuf::from(format!("/s/{id}.jsonl")),
            modified: now - Duration::from_secs(secs_ago),
        }
    }

    #[test]
    fn a_session_is_picked_by_its_number_in_the_list_or_a_unique_id_prefix() {
        let now = std::time::SystemTime::now();
        let all = [
            found("3f2a91c0-aaaa", 10, now),
            found("3f9b0000-bbbb", 20, now),
            found("12345678-cccc", 30, now),
            found("9ac6fd7c-dddd", 40, now),
        ];
        assert_eq!(pick("1", &all).unwrap().id, "3f2a91c0-aaaa");
        assert_eq!(pick("3", &all).unwrap().id, "12345678-cccc");
        assert_eq!(pick("3f2", &all).unwrap().id, "3f2a91c0-aaaa");
        assert_eq!(pick("12345678-cccc", &all).unwrap().id, "12345678-cccc");
        // Past the list's numbers, digits are an id prefix.
        assert_eq!(pick("123", &all).unwrap().id, "12345678-cccc");
        let e = pick("3f", &all).unwrap_err().to_string();
        assert!(
            e.contains("3f2a91c0-aaaa") && e.contains("3f9b0000-bbbb"),
            "{e}"
        );
        // A list number past the end is an error, never an id prefix: an
        // id that happens to start with 9 is not session 9.
        let e = pick("9", &all).unwrap_err().to_string();
        assert!(e.contains("no session 9") && e.contains("4 listed"), "{e}");
        assert!(pick("5", &all).is_err());
        assert!(pick("0", &all).is_err());
        assert!(pick("zz", &all).is_err());
    }

    #[test]
    fn the_list_shows_age_prompts_and_the_first_prompt_newest_first() {
        let now = std::time::SystemTime::now();
        let o = |n, p: Option<&str>| dizzi_loop::resume::Outline {
            prompts: n,
            first_prompt: p.map(str::to_string),
        };
        let long = "x".repeat(200);
        let rows = [
            (found("aaaaaaaa-1", 5, now), o(1, Some("hi"))),
            (
                found("bbbbbbbb-2", 3 * 3600, now),
                o(4, Some("fix the parser\nit drops tabs")),
            ),
            (found("cccccccc-3", 3 * 86400, now), o(0, None)),
            (found("dddddddd-4", 90, now), o(2, Some(&long))),
        ];
        let text = listing(&rows, "aaaaaaaa-1", 4, now);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 5, "{text}");
        assert!(lines[0].contains("/resume N"), "{text}");
        assert!(
            lines[1].contains(" 1 ")
                && lines[1].contains("just now")
                && lines[1].contains("aaaaaaaa")
                && lines[1].contains("(this one)"),
            "{text}"
        );
        assert!(
            lines[2].contains("3h ago")
                && lines[2].contains("4 prompts")
                && lines[2].contains("\"fix the parser\""),
            "{text}"
        );
        assert!(
            lines[3].contains("3d ago") && lines[3].contains("no prompts"),
            "{text}"
        );
        assert!(
            lines[4].contains("1m ago") && lines[4].contains('…'),
            "{text}"
        );
        assert!(!text.contains("bbbbbbbb-2"), "ids are shortened: {text}");
        let more = listing(&rows[..1], "z", 12, now);
        assert!(more.contains("11 older"), "{more}");
    }

    #[test]
    fn sessions_are_listed_newest_first_and_only_from_this_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let at = |id: &str, cwd: &str, secs: u64| {
            let p = dir.path().join(format!("{id}.jsonl"));
            std::fs::write(
                &p,
                format!(
                    r#"{{"type":"system","subtype":"dizzi_session","sessionId":"{id}","cwd":"{cwd}"}}"#
                ) + "\n",
            )
            .unwrap();
            let t = std::time::UNIX_EPOCH + Duration::from_secs(secs);
            std::fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(t)
                .unwrap();
        };
        at("a", "/w", 100);
        at("b", "/w", 300);
        at("c", "/other", 400);
        at("d", "/w", 200);
        let ids: Vec<String> = sessions_in(dir.path(), Path::new("/w"))
            .unwrap()
            .into_iter()
            .map(|f| f.id)
            .collect();
        assert_eq!(ids, ["b", "d", "a"]);
        assert!(sessions_in(&dir.path().join("missing"), Path::new("/w"))
            .unwrap()
            .is_empty());
    }
}
