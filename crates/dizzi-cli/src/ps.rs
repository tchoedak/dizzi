//! /ps and `dizzi ps`: every live dizzi session and the processes its bash
//! tool started, with `k` to kill a process group or end a whole session.
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{self, Event};
use dizzi_loop::live::{self, Row, Snapshot};

use crate::focus::{clean, Line, Style};
use crate::guide::Key;
use crate::guide_term::{key, Frame, Raw};
use crate::theme::Palette;

/// How long a killed group gets to exit on SIGTERM before SIGKILL.
const GRACE: Duration = Duration::from_secs(3);
const REFRESH: Duration = Duration::from_secs(1);
/// Rows shown at once.
const WINDOW: usize = 14;

struct State {
    snap: Snapshot,
    rows: Vec<Row>,
    /// Why ports could not be read, if they could not.
    ports_error: Option<String>,
}

fn load(home: &Path) -> Result<State> {
    let snap = live::snapshot(home)?;
    let pids: Vec<u32> = snap
        .sessions
        .iter()
        .flat_map(|s| s.jobs.iter().flat_map(|j| j.procs.iter().map(|p| p.pid)))
        .collect();
    let (ports, ports_error) = match live::ports(&pids) {
        Ok(p) => (p, None),
        Err(e) => (HashMap::new(), Some(format!("{e:#}"))),
    };
    let home_dir = std::env::var("HOME").ok();
    let rows = live::rows(&snap, &ports, home_dir.as_deref());
    Ok(State {
        snap,
        rows,
        ports_error,
    })
}

fn title(s: &State) -> String {
    let procs: usize = s
        .snap
        .sessions
        .iter()
        .flat_map(|x| &x.jobs)
        .map(|j| j.procs.len())
        .sum();
    let n = s.snap.sessions.len();
    format!(
        "Live dizzi sessions · {n} session{} · {procs} process{}",
        if n == 1 { "" } else { "s" },
        if procs == 1 { "" } else { "es" }
    )
}

/// Prints the list, for `dizzi ps` outside a terminal.
pub fn print(home: &Path) -> Result<()> {
    let s = load(home)?;
    println!("{}", title(&s));
    for r in &s.rows {
        println!("{}{}", if r.depth == 0 { "" } else { "  └ " }, r.text);
    }
    report_problems(&s, |l| println!("{l}"));
    Ok(())
}

fn report_problems(s: &State, mut say: impl FnMut(String)) {
    for (path, e) in &s.snap.broken {
        say(format!("unreadable record {}: {e}", path.display()));
    }
    if let Some(e) = &s.ports_error {
        say(format!("ports unavailable: {e}"));
    }
}

/// What `k` on a row would do, or why it does nothing.
enum Kill {
    Job(Vec<live::Target>, String),
    Session(Vec<live::Target>, String),
    Refused(String),
}

fn kill_for(s: &State, row: &Row) -> Kill {
    let sess = &s.snap.sessions[row.session];
    match row.job {
        Some(j) => {
            let job = &sess.jobs[j];
            let leader = job.procs.first().map_or(job.pgid, |p| p.pid);
            Kill::Job(
                live::job_targets(job),
                format!("pid {leader} ({})", one_line(&job.command, 60)),
            )
        }
        None if sess.this => Kill::Refused("This is the current session; /exit ends it.".into()),
        None => {
            let n: usize = sess.jobs.iter().map(|j| j.procs.len()).sum();
            Kill::Session(
                live::session_targets(sess),
                format!(
                    "session {} ({}){}",
                    sess.record.pid,
                    live::tilde(&sess.record.cwd, std::env::var("HOME").ok().as_deref()),
                    match n {
                        0 => String::new(),
                        1 => " and its 1 process".into(),
                        n => format!(" and its {n} processes"),
                    }
                ),
            )
        }
    }
}

fn one_line(s: &str, max: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() > max {
        format!("{}…", s.chars().take(max - 1).collect::<String>())
    } else {
        s
    }
}

/// The interactive view. What it killed stays in the scrollback.
pub fn view(home: &Path, paint: Option<Palette>) -> Result<()> {
    let _raw = Raw::take()?;
    let mut frame = Frame::default();
    let mut s = load(home)?;
    let mut loaded = Instant::now();
    let mut at = 0usize;
    // The row awaiting y to end its session.
    let mut confirm: Option<usize> = None;
    let mut note: Option<(Style, String)> = None;
    let mut done: Vec<Line> = Vec::new();
    loop {
        if loaded.elapsed() >= REFRESH && confirm.is_none() {
            s = load(home)?;
            loaded = Instant::now();
        }
        at = at.min(s.rows.len().saturating_sub(1));
        let mut lines = vec![Line::new().push(Style::Bold, title(&s))];
        if s.rows.is_empty() {
            lines.push(Line::new().push(Style::Dim, "  nothing running"));
        }
        let first = at
            .saturating_sub(WINDOW / 2)
            .min(s.rows.len().saturating_sub(WINDOW));
        for (i, r) in s.rows.iter().enumerate().skip(first).take(WINDOW) {
            let sel = i == at;
            let style = match (sel, r.depth) {
                (true, _) => Style::Accent,
                (false, 0) => Style::Plain,
                _ => Style::Dim,
            };
            let mark = if sel { "› " } else { "  " };
            let indent = if r.depth == 0 { "" } else { "  └ " };
            lines.push(
                Line::new()
                    .push(style, mark)
                    .push(Style::Faint, indent)
                    .push(style, clean(&r.text)),
            );
            if sel {
                if let Some(d) = &r.detail {
                    let pad = if r.depth == 0 { "    " } else { "        " };
                    for l in d.lines().take(4) {
                        lines.push(Line::new().push(Style::Faint, format!("{pad}{}", clean(l))));
                    }
                }
            }
        }
        report_problems(&s, |l| lines.push(Line::new().push(Style::Yellow, l)));
        if let Some((style, n)) = &note {
            lines.push(Line::new().push(*style, n.clone()));
        }
        let hint = match confirm.map(|i| kill_for(&s, &s.rows[i])) {
            Some(Kill::Session(_, what)) => {
                lines.push(Line::new().push(Style::Red, format!("End {what}?")));
                "y end it · any other key cancel".to_string()
            }
            _ => format!(
                "↑↓ {}/{} · k kill · r refresh · Esc close",
                (at + 1).min(s.rows.len()),
                s.rows.len()
            ),
        };
        lines.push(Line::new().push(Style::Dim, hint));
        frame.draw(&lines, None, paint)?;

        if !event::poll(REFRESH)? {
            continue;
        }
        let k = match event::read()? {
            Event::Key(k) => key(k),
            _ => None,
        };
        let Some(k) = k else { continue };
        if let Some(i) = confirm.take() {
            if k == Key::Char('y') {
                if let Kill::Session(targets, what) = kill_for(&s, &s.rows[i]) {
                    note = Some(outcome(
                        &mut done,
                        live::kill(&targets, GRACE),
                        "ended",
                        &what,
                    ));
                    let path = s.snap.sessions[s.rows[i].session].path.clone();
                    if let Err(e) = std::fs::remove_file(&path) {
                        if e.kind() != std::io::ErrorKind::NotFound {
                            note = Some((Style::Red, format!("remove {}: {e}", path.display())));
                        }
                    }
                    s = load(home)?;
                    loaded = Instant::now();
                }
            } else {
                note = Some((Style::Dim, "cancelled".into()));
            }
            continue;
        }
        match k {
            Key::Esc | Key::Interrupt | Key::Char('q') => {
                frame.close(&done, paint)?;
                return Ok(());
            }
            Key::Up if !s.rows.is_empty() => at = (at + s.rows.len() - 1) % s.rows.len(),
            Key::Down if !s.rows.is_empty() => at = (at + 1) % s.rows.len(),
            Key::Char('r') => {
                s = load(home)?;
                loaded = Instant::now();
                note = None;
            }
            Key::Char('k') if !s.rows.is_empty() => match kill_for(&s, &s.rows[at]) {
                Kill::Refused(why) => note = Some((Style::Yellow, why)),
                Kill::Session(..) => confirm = Some(at),
                Kill::Job(targets, what) => {
                    note = Some(outcome(
                        &mut done,
                        live::kill(&targets, GRACE),
                        "killed",
                        &what,
                    ));
                    s = load(home)?;
                    loaded = Instant::now();
                }
            },
            _ => {}
        }
    }
}

fn outcome(done: &mut Vec<Line>, r: Result<()>, verb: &str, what: &str) -> (Style, String) {
    let (style, text) = match r {
        Ok(()) => (Style::Green, format!("{verb} {what}")),
        Err(e) => (Style::Red, format!("could not kill {what}: {e:#}")),
    };
    done.push(Line::new().push(style, format!("dizzi: {text}")));
    (style, text)
}
