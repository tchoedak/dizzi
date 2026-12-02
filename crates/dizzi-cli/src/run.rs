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
use dizzi_loop::agent::{Agent, Origin, TurnEnd};
use dizzi_loop::anthropic::Anthropic;
use dizzi_loop::api::{parse_model, Effort, Model, Pricing, Provider, Settings, Usage};
use dizzi_loop::chat::Chat;
use dizzi_loop::gating::GateStats;
use dizzi_loop::harness::{Daemon, Detached, Harness};
use dizzi_loop::responses::Responses;
use dizzi_loop::tools::Workspace;
use dizzi_loop::view::{Plain, View};
use signal_hook::consts::SIGINT;

use crate::focus::{summary_line, Focus, Line, Style, Summary};
use crate::mascot::{Face, DOZING};
use crate::prompt::Read;
use crate::tty::Tty;

/// Review wakes followed in one `-p` run.
const MAX_WAKES: usize = 3;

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
    /// Print turns as plain lines even at a terminal (`--plain`).
    pub plain: bool,
}

/// How turns reach the screen: the live box at a terminal, else plain
/// lines.
struct Screen {
    focus: Option<Focus>,
    /// The terminal the human types at, quieted while a turn runs.
    tty: Option<Tty>,
    /// How the cost lines price the session's tokens.
    pricing: Pricing,
}

/// `path` with the home directory as `~`.
fn tilde(path: &Path) -> String {
    match dizzi_contracts::paths::user_home() {
        Ok(home) => match path.strip_prefix(&home) {
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => path.display().to_string(),
        },
        Err(_) => path.display().to_string(),
    }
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
        eprintln!("{}", cost_line(&end.usage, &agent.total, &screen.pricing));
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
    let color = focus.color();
    let model = &screen.pricing;
    let line = summary_line(&Summary {
        face,
        calls: fin.calls,
        took: fin.took,
        cost: &dollars(&end.usage, model),
        context: &k(agent.ledger().context_tokens),
        session: &dollars(&agent.total, model),
        verdict: verdict(&end.stop_reason, face),
    });
    let mut out = String::new();
    out.push_str(&line.render(color));
    out.push('\n');
    for n in fin.notes.iter().filter(|n| *n != "dizzi: interrupted") {
        let l = Line::new()
            .push(Style::Yellow, "! ")
            .push(Style::Dim, n.as_str());
        out.push_str(&l.render(color));
        out.push('\n');
    }
    if let Some(g) = gate_line(&agent.gate.stats) {
        out.push_str(&Line::new().push(Style::Faint, g).render(color));
        out.push('\n');
    }
    let answer = end.text.trim();
    if !answer.is_empty() {
        let width = crossterm::terminal::size().map_or(80, |(w, _)| w as usize);
        out.push('\n');
        out.push_str(&crate::focus::wrap(answer, width.saturating_sub(1)));
        out.push('\n');
    }
    print!("{out}");
    std::io::stdout().flush()?;
    Ok((end, face))
}

enum Input {
    Line(String),
    Wake(String),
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
        None if u.unreported => "tokens unreported".into(),
        None => "price unknown".into(),
    }
}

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

pub fn cost_line(turn: &Usage, total: &Usage, model: &Pricing) -> String {
    format!(
        "[turn: in {} (cache read {}, written {}) out {}{} · {} | session {}]",
        k(turn.input),
        k(turn.cache_read),
        k(turn.cache_write),
        k(turn.output),
        searches(turn),
        dollars(turn, model),
        dollars(total, model)
    )
}

/// The session's tokens and cost, shown when the REPL ends.
pub fn session_line(total: &Usage, model: &Pricing) -> String {
    format!(
        "[session: in {} (cache read {}, written {}) out {}{} · {}]",
        k(total.input),
        k(total.cache_read),
        k(total.cache_write),
        k(total.output),
        searches(total),
        dollars(total, model)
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
/// else the defaults. A resumed session keeps its model, since its thinking
/// blocks and its headers' shape belong to that model.
/// `web` is false for `--no-web`. A new session gets the web tools where
/// its model has them; a resumed one keeps the tool list it ran with, which
/// its thinking was made with.
pub fn settings_for(
    recorded: Option<&Settings>,
    model: Option<String>,
    effort: Option<Effort>,
    max_tokens: Option<u32>,
    web: bool,
) -> Result<Settings> {
    let base = recorded.cloned().unwrap_or_default();
    let model = model.as_deref().map(parse_model).transpose()?;
    if let (Some(r), Some((p, m))) = (recorded, &model) {
        if (p, m) != (&r.provider, &r.model) {
            anyhow::bail!(
                "the session ran on {}; resuming it on {} would drop its thinking",
                r.model_label(),
                Settings {
                    provider: p.clone(),
                    model: m.clone(),
                    ..base.clone()
                }
                .model_label()
            );
        }
    }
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

/// The newest session that ran in `root`, by its transcript's change time.
pub fn newest_session(sessions: &Path, root: &Path) -> Result<String> {
    let mut found: Option<(std::time::SystemTime, String)> = None;
    let entries = match std::fs::read_dir(sessions) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            anyhow::bail!("no dizzi run session to resume in {}", root.display())
        }
        Err(e) => return Err(e).with_context(|| format!("read {}", sessions.display())),
    };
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
        if found.as_ref().map_or(true, |(t, _)| modified > *t) {
            found = Some((modified, id));
        }
    }
    found
        .map(|(_, id)| id)
        .ok_or_else(|| anyhow::anyhow!("no dizzi run session to resume in {}", root.display()))
}

pub fn run(args: RunArgs, home: &Path, socket: PathBuf) -> Result<u8> {
    let cwd = std::env::current_dir().context("current directory")?;
    let workspace = Workspace::new(&workspace_root(&cwd), args.sandbox)?;
    let color = color();
    let screen = Screen {
        focus: (std::io::stdout().is_terminal() && !args.plain)
            .then(|| Focus::new(workspace.live.clone(), color)),
        tty: None,
        pricing: Pricing::Unknown,
    };
    let mut screen = Screen {
        tty: (screen.focus.is_some() && std::io::stdin().is_terminal()).then(Tty::default),
        ..screen
    };
    let sessions = home.join("sessions");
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
    let settings = settings_for(
        resumed.as_ref().map(|r| &r.settings),
        args.model,
        args.effort,
        args.max_tokens,
        args.web,
    )?;
    let model: Arc<dyn Model> = match &settings.provider {
        Provider::Anthropic => Arc::new(Anthropic::from_env()?),
        Provider::OpenAI => Arc::new(Responses::new(dizzi_loop::providers::load(
            home,
            dizzi_loop::providers::OPENAI,
        )?)),
        Provider::Chat(name) => Arc::new(Chat::new(name, dizzi_loop::providers::load(home, name)?)),
    };
    // Refused here, before the session starts, rather than at the first
    // request.
    let effort = match model.effort(settings.effort) {
        Ok(Some(_)) => settings.effort.to_string(),
        Ok(None) if args.effort.is_some() => anyhow::bail!(
            "{} is not sent an effort; for models that think, set reasoning_effort = true under [{}] in ~/.dizzi/{}",
            settings.provider.name(),
            settings.provider.name(),
            dizzi_loop::providers::FILE
        ),
        Ok(None) => "not sent".into(),
        Err(e) => return Err(e.context(format!("--effort for {}", settings.model_label()))),
    };
    screen.pricing = model.pricing(&settings.model);
    let harness: Arc<dyn Harness> = if args.daemon {
        Arc::new(Daemon::new(DaemonClient::new(socket)))
    } else {
        Arc::new(Detached)
    };
    let out: Box<dyn View> = match &screen.focus {
        Some(f) => f.view(),
        None => Box::new(Plain::new(Box::new(std::io::stdout()))),
    };
    let mut agent = match resumed {
        None => {
            let user = dizzi_loop::instructions::user(
                home,
                &crate::transcript::claude_config_dir()?,
                &dizzi_contracts::paths::user_home()?,
            );
            Agent::new(model, harness, workspace, settings, user, &sessions, out)?
        }
        Some(mut r) => {
            let note = format!(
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
            );
            r.settings = settings;
            let a = Agent::resume(model, harness, workspace, r, &sessions, out)?;
            eprintln!("{note}");
            a
        }
    };
    agent.header = args.header;
    agent.gating = args.gating;
    agent.nap_at = args.nap_at;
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
                if args.sandbox { "on" } else { "OFF" },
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
            "header {} · gating {} · nap {nap} · web {web}",
            if args.header { "on" } else { "off" },
            if args.gating { "on" } else { "off" },
        ),
    );
    let instructions = Line::new().push(
        Style::Faint,
        format!(
            "instructions: {}",
            instructions_line(&agent.instructions, args.resume.is_some())
        ),
    );
    let styled = color && std::io::stderr().is_terminal();
    for l in [banner, place, details, instructions] {
        eprintln!("{}", l.render(styled));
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

    if let Some(p) = args.prompt {
        let (mut end, _) = run_turn(&screen, &mut agent, &p, Origin::Human)?;
        if end.stop_reason == "interrupted" {
            return Ok(130);
        }
        let first = end.stop_reason.clone();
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

    eprintln!(
        "{}",
        Line::new()
            .push(
                Style::Faint,
                "Type a request; Ctrl-C interrupts a turn; /exit, end of input or Ctrl-C twice quits."
            )
            .render(color && std::io::stderr().is_terminal())
    );
    let (tx, rx) = mpsc::channel::<Input>();
    // At a terminal, the line editor reads the prompt; otherwise (a pipe, a
    // script) each line is one prompt.
    let mut term = std::io::stdin().is_terminal().then(|| {
        let mut t = crate::prompt::Terminal::default();
        if screen.focus.is_some() {
            t.face = Face::Idle.glyph();
            t.color = color;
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
    let mut prompted = false;
    let mut last_idle_interrupt: Option<Instant> = None;
    loop {
        let input = match term.as_mut() {
            Some(t) => {
                t.begin()?;
                match rx.try_recv() {
                    Ok(wake) => {
                        t.end()?;
                        wake
                    }
                    Err(_) => match t.read(Duration::from_millis(100))? {
                        Read::Submit(s) => Input::Line(s),
                        Read::Eof => Input::Eof,
                        Read::Interrupt => Input::Interrupt,
                        Read::Idle if idle_interrupt() => Input::Interrupt,
                        Read::Idle => continue,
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
            Input::Line(l) if l.trim() == "/exit" => break,
            Input::Line(l) if l.trim().is_empty() => continue,
            Input::Line(l) => (l, Origin::Human),
            Input::Wake(w) => {
                eprintln!("\ndizzi review: a second model found something; continuing");
                (w, Origin::Review)
            }
        };
        let end: TurnEnd = match run_turn(&screen, &mut agent, &text, origin.clone()) {
            Ok((e, face)) => {
                if let Some(t) = term.as_mut().filter(|t| !t.face.is_empty()) {
                    t.face = face.glyph();
                }
                e
            }
            Err(e) => {
                eprintln!("dizzi: the turn failed: {e:#}");
                continue;
            }
        };
        // An interrupted turn is the human steering, not one to review.
        if args.review && end.stop_reason != "interrupted" {
            let harness = agent.harness();
            let req = agent.review_request(&end, &origin);
            let tx = tx.clone();
            thread::spawn(move || {
                if let Some(w) = harness.review(&req) {
                    let _ = tx.send(Input::Wake(w));
                }
            });
        }
    }
    // Hand the terminal back before the last line.
    drop(term);
    let last = session_line(&agent.total, &screen.pricing);
    if screen.focus.is_some() {
        let l = Line::new()
            .push(Style::Accent, DOZING)
            .push(Style::Dim, format!(" {last}"));
        eprintln!("{}", l.render(color));
    } else {
        eprintln!("{last}");
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let line = cost_line(&u, &u, &Pricing::Anthropic("claude-opus-5-5".into()));
        assert!(
            line.starts_with("[turn: in 1.5k (cache read 12.0k, written 0) out 200 · ~$0.01"),
            "{line}"
        );
        assert!(cost_line(&u, &u, &Pricing::Unknown).contains("price unknown"));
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
            session_line(&total, &Pricing::Anthropic("claude-opus-5-5".into())),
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
        let line = cost_line(&turn, &total, &Pricing::Anthropic("claude-opus-5-5".into()));
        assert!(line.contains("· ~$0.01 |"), "{line}");
        assert!(line.ends_with("| session ~$1.80]"), "{line}");
    }

    #[test]
    fn a_resumed_session_keeps_its_settings_unless_given_and_never_its_model() {
        let recorded = Settings {
            provider: Provider::Anthropic,
            model: "claude-sonnet-5-5".into(),
            effort: Effort::Low,
            max_tokens: 8000,
            web: false,
        };
        // A session that ran without the web tools keeps running without.
        let s = settings_for(Some(&recorded), None, Some(Effort::Max), None, true).unwrap();
        assert!(!s.web);
        assert_eq!(
            (s.model.as_str(), s.effort, s.max_tokens),
            ("claude-sonnet-5-5", Effort::Max, 8000)
        );
        for same in ["claude-sonnet-5-5", "anthropic:claude-sonnet-5-5"] {
            assert!(settings_for(Some(&recorded), Some(same.into()), None, None, true).is_ok());
        }
        let e = settings_for(None, Some("Bad Name:m".into()), None, None, true)
            .unwrap_err()
            .to_string();
        assert!(e.contains("not a provider name"), "{e}");
        // A Chat host: no web tools, and a session on it resumes only on it.
        let local = settings_for(None, Some("ollama:qwen3:4b".into()), None, None, true).unwrap();
        assert_eq!(local.provider, Provider::Chat("ollama".into()));
        assert!(!local.web);
        let e = settings_for(Some(&local), Some("qwen3:4b".into()), None, None, true)
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("ran on ollama:qwen3:4b; resuming it on qwen3:4b"),
            "{e}"
        );
        let e = settings_for(
            Some(&recorded),
            Some("claude-opus-5-5".into()),
            None,
            None,
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("would drop its thinking"), "{e}");
        assert_eq!(
            settings_for(None, None, None, None, true).unwrap(),
            Settings::default()
        );
    }

    #[test]
    fn web_tools_go_where_the_model_has_them_and_stay_as_the_session_ran() {
        let new = |model: &str, web| {
            settings_for(None, Some(model.into()), None, None, web)
                .unwrap()
                .web
        };
        assert!(new("claude-opus-5-5", true));
        assert!(!new("claude-opus-5-5", false));
        assert!(!new("claude-haiku-5-5", true));
        let with_web = Settings::default();
        let e = settings_for(Some(&with_web), None, None, None, false)
            .unwrap_err()
            .to_string();
        assert!(e.contains("without them would drop its thinking"), "{e}");
        assert!(
            settings_for(Some(&with_web), None, None, None, true)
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
}
