//! `noesis run`: noesis's own agent loop in a plain line REPL, or for one
//! prompt with `-p`. The review runs in the background after each turn; if
//! it finds something, the session continues with its findings, as a
//! Claude Code wake does.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;

use anyhow::{Context, Result};
use noesis_client::DaemonClient;
use noesis_loop::agent::{Agent, Origin, TurnEnd};
use noesis_loop::api::{Anthropic, Settings, Usage};
use noesis_loop::gating::GateStats;
use noesis_loop::harness::{Daemon, Detached, Harness};
use noesis_loop::tools::Workspace;

/// Review wakes followed in one `-p` run.
const MAX_WAKES: usize = 3;

pub struct RunArgs {
    pub prompt: Option<String>,
    pub settings: Settings,
    pub sandbox: bool,
    pub daemon: bool,
    pub review: bool,
    pub header: bool,
    pub gating: bool,
}

enum Input {
    Line(String),
    Wake(String),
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

pub fn cost_line(turn: &Usage, total: &Usage, model: &str) -> String {
    let k = |n: u64| {
        if n >= 1000 {
            format!("{:.1}k", n as f64 / 1000.0)
        } else {
            n.to_string()
        }
    };
    let dollars = |u: &Usage| {
        u.dollars(model)
            .map_or("price unknown".into(), |d| format!("~${d:.2}"))
    };
    format!(
        "[turn: in {} (cache read {}, written {}) out {} · {} | session {}]",
        k(turn.input),
        k(turn.cache_read),
        k(turn.cache_write),
        k(turn.output),
        dollars(turn),
        dollars(total)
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

pub fn run(args: RunArgs, home: &Path, socket: PathBuf) -> Result<u8> {
    let cwd = std::env::current_dir().context("current directory")?;
    let workspace = Workspace::new(&workspace_root(&cwd), args.sandbox)?;
    let model = Arc::new(Anthropic::from_env()?);
    let harness: Arc<dyn Harness> = if args.daemon {
        Arc::new(Daemon::new(DaemonClient::new(socket)))
    } else {
        Arc::new(Detached)
    };
    let mut agent = Agent::new(
        model,
        harness,
        workspace,
        args.settings.clone(),
        &home.join("sessions"),
        Box::new(std::io::stdout()),
    )?;
    agent.header = args.header;
    agent.gating = args.gating;
    eprintln!(
        "noesis run · {} · effort {} · {} · sandbox {} · header {} · gating {} · transcript {}",
        agent.settings.model,
        agent.settings.effort,
        agent.workspace.root.display(),
        if args.sandbox { "on" } else { "OFF" },
        if args.header { "on" } else { "off" },
        if args.gating { "on" } else { "off" },
        agent.transcript_path().display()
    );

    if let Some(p) = args.prompt {
        let mut end = agent.turn(&p, Origin::Human)?;
        eprintln!(
            "{}",
            cost_line(&end.usage, &agent.total, &agent.settings.model)
        );
        if let Some(g) = gate_line(&agent.gate.stats) {
            eprintln!("{g}");
        }
        let first = end.stop_reason.clone();
        // Every turn goes to review: noesisd reviews the human's turns and
        // links a woken one to the review that woke it.
        let mut origin = Origin::Human;
        if args.review {
            // noesisd never reviews a fix turn, so this ends after one wake;
            // the bound is a second guard.
            for _ in 0..MAX_WAKES {
                let req = agent.review_request(&end, &origin);
                let Some(w) = agent.harness().review(&req) else {
                    break;
                };
                eprintln!("noesis review: a second model found something; continuing");
                end = agent.turn(&w, Origin::Review)?;
                origin = Origin::Review;
                eprintln!(
                    "{}",
                    cost_line(&end.usage, &agent.total, &agent.settings.model)
                );
                if let Some(g) = gate_line(&agent.gate.stats) {
                    eprintln!("{g}");
                }
            }
        }
        return Ok(if first == "refusal" { 3 } else { 0 });
    }

    eprintln!("Type a request; /exit or end of input quits.");
    let (tx, rx) = mpsc::channel::<Input>();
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
    let prompt = || {
        eprint!("\n› ");
        let _ = std::io::stderr().flush();
    };
    prompt();
    while let Ok(input) = rx.recv() {
        let (text, origin) = match input {
            Input::Eof => break,
            Input::Line(l) if l.trim() == "/exit" => break,
            Input::Line(l) if l.trim().is_empty() => {
                prompt();
                continue;
            }
            Input::Line(l) => (l, Origin::Human),
            Input::Wake(w) => {
                eprintln!("\nnoesis review: a second model found something; continuing");
                (w, Origin::Review)
            }
        };
        let end: TurnEnd = match agent.turn(&text, origin.clone()) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("noesis: the turn failed: {e:#}");
                prompt();
                continue;
            }
        };
        eprintln!(
            "{}",
            cost_line(&end.usage, &agent.total, &agent.settings.model)
        );
        if let Some(g) = gate_line(&agent.gate.stats) {
            eprintln!("{g}");
        }
        if args.review {
            let harness = agent.harness();
            let req = agent.review_request(&end, &origin);
            let tx = tx.clone();
            thread::spawn(move || {
                if let Some(w) = harness.review(&req) {
                    let _ = tx.send(Input::Wake(w));
                }
            });
        }
        prompt();
    }
    eprintln!(
        "{}",
        cost_line(&Usage::default(), &agent.total, &agent.settings.model)
    );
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
        };
        let line = cost_line(&u, &u, "claude-opus-5-5");
        assert!(
            line.starts_with("[turn: in 1.5k (cache read 12.0k, written 0) out 200 · ~$0.01"),
            "{line}"
        );
        assert!(cost_line(&u, &u, "other").contains("price unknown"));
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
    fn the_cost_line_shows_a_session_total_above_a_dollar() {
        let turn = Usage {
            input: 1500,
            output: 200,
            cache_read: 12_000,
            cache_write: 0,
        };
        // 0.80 input + 0.60 output + 0.20 cache read + 0.20 cache write.
        let total = Usage {
            input: 200_000,
            output: 30_000,
            cache_read: 1_000_000,
            cache_write: 40_000,
        };
        let line = cost_line(&turn, &total, "claude-opus-5-5");
        assert!(line.contains("· ~$0.01 |"), "{line}");
        assert!(line.ends_with("| session ~$1.80]"), "{line}");
    }
}
