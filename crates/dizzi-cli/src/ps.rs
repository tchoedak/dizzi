//! /ps and `dizzi ps`: a full-screen task manager for every live dizzi
//! session and the processes its bash tool started. ↑↓ move, ←→ fold a
//! session, `k` kills a process group, `K` ends a session, `s` sorts, `/`
//! filters. The table is built by pure functions below; `view` draws it.
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::{cursor, execute, queue, terminal};
use dizzi_loop::live::{self, Snapshot};

use crate::focus::{clean, Line, Style};
use crate::guide_term::Raw;
use crate::theme::Palette;

/// How long a killed group gets to exit on SIGTERM before SIGKILL.
const GRACE: Duration = Duration::from_secs(3);
const REFRESH: Duration = Duration::from_secs(1);
/// Lines around the table: title, rule, header, rule, two detail lines,
/// rule, key bar.
const CHROME: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sort {
    Tree,
    Cpu,
    Mem,
    Up,
}

impl Sort {
    fn next(self) -> Self {
        match self {
            Sort::Tree => Sort::Cpu,
            Sort::Cpu => Sort::Mem,
            Sort::Mem => Sort::Up,
            Sort::Up => Sort::Tree,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Sort::Tree => "started",
            Sort::Cpu => "cpu",
            Sort::Mem => "mem",
            Sort::Up => "up",
        }
    }
}

/// What a row is, kept across refreshes so the selection follows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Id {
    Session(u32),
    Proc(u32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub id: Id,
    pub session: usize,
    pub job: Option<usize>,
    pub pid: u32,
    pub cpu_tenths: u32,
    pub rss_kib: u64,
    pub up: String,
    pub port: String,
    pub what: String,
    /// Shown at the right end: `running now`, `this session`.
    pub tag: String,
    /// A session whose processes are hidden.
    pub folded: bool,
    /// A session with processes: it shows a fold arrow.
    pub parent: bool,
}

/// `[[dd-]hh:]mm:ss` as seconds.
pub(crate) fn seconds(etime: &str) -> u64 {
    let (days, rest) = match etime.split_once('-') {
        Some((d, r)) => (d.parse().unwrap_or(0), r),
        None => (0u64, etime),
    };
    rest.split(':')
        .fold(0u64, |acc, p| acc * 60 + p.parse::<u64>().unwrap_or(0))
        + days * 86_400
}

pub(crate) fn mem(kib: u64) -> String {
    match kib {
        k if k >= 1024 * 1024 => format!("{:.1}G", k as f64 / (1024.0 * 1024.0)),
        k if k >= 1024 => format!("{}M", k / 1024),
        k => format!("{k}K"),
    }
}

pub(crate) fn cpu(tenths: u32) -> String {
    format!("{}.{}", tenths / 10, tenths % 10)
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn short(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        format!("{}…", s.chars().take(max - 1).collect::<String>())
    } else {
        s.to_string()
    }
}

/// The table's rows: each session, then (unless folded) its processes.
pub(crate) fn table(
    snap: &Snapshot,
    ports: &HashMap<u32, Vec<u16>>,
    home_dir: Option<&str>,
    sort: Sort,
    filter: &str,
    folded: &HashSet<u32>,
) -> Vec<Entry> {
    let filter = filter.to_lowercase();
    let hit = |e: &Entry| {
        filter.is_empty()
            || e.what.to_lowercase().contains(&filter)
            || e.port.contains(&filter)
            || e.pid.to_string().contains(&filter)
    };
    let key = |e: &Entry| match sort {
        Sort::Tree => 0,
        Sort::Cpu => u64::MAX - e.cpu_tenths as u64,
        Sort::Mem => u64::MAX - e.rss_kib,
        Sort::Up => u64::MAX - seconds(&e.up),
    };
    let mut groups: Vec<(Entry, Vec<Entry>)> = Vec::new();
    for (si, s) in snap.sessions.iter().enumerate() {
        let r = &s.record;
        let mut what = format!("{} · {}", live::tilde(&r.cwd, home_dir), r.model);
        if let Some(g) = r.goal.as_deref().filter(|_| !s.this) {
            what.push_str(&format!(" · \"{}\"", short(&one_line(g), 48)));
        }
        let head = Entry {
            id: Id::Session(r.pid),
            session: si,
            job: None,
            pid: r.pid,
            cpu_tenths: s.proc.cpu_tenths,
            rss_kib: s.proc.rss_kib,
            up: s.proc.elapsed.clone(),
            port: String::new(),
            what,
            tag: if s.this {
                "this session".into()
            } else {
                String::new()
            },
            folded: folded.contains(&r.pid),
            parent: s.jobs.iter().any(|j| !j.procs.is_empty()),
        };
        let mut kids = Vec::new();
        for (ji, j) in s.jobs.iter().enumerate() {
            for (pi, p) in j.procs.iter().enumerate() {
                let first = pi == 0;
                let port = ports
                    .get(&p.pid)
                    .map(|v| {
                        v.iter()
                            .map(|p| format!(":{p}"))
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default();
                kids.push(Entry {
                    id: Id::Proc(p.pid),
                    session: si,
                    job: Some(ji),
                    pid: p.pid,
                    cpu_tenths: p.cpu_tenths,
                    rss_kib: p.rss_kib,
                    up: p.elapsed.clone(),
                    port,
                    // The call's command says what was started; the rest of
                    // its group shows what each process is.
                    what: one_line(if first { &j.command } else { &p.command }),
                    tag: if first && j.running {
                        "running now".into()
                    } else {
                        String::new()
                    },
                    folded: false,
                    parent: false,
                });
            }
        }
        if !hit(&head) {
            kids.retain(|k| hit(k));
            if kids.is_empty() {
                continue;
            }
        }
        kids.sort_by_key(|k| key(k));
        groups.push((head, kids));
    }
    // The current session stays first; the rest follow the sort.
    groups.sort_by_key(|(h, _)| (h.tag != "this session", key(h)));
    let mut out = Vec::new();
    for (h, kids) in groups {
        let fold = h.folded;
        out.push(h);
        if !fold {
            out.extend(kids);
        }
    }
    out
}

/// The column header, aligned with `cells`.
pub(crate) fn header() -> String {
    format!(
        "  {:>7}  {:>5}  {:>5}  {:>8}  {:<11} {}",
        "PID", "CPU", "MEM", "UP", "PORT", "WHAT"
    )
}

/// One row as text, `width` wide: columns, then WHAT, then the tag at the
/// right edge.
pub(crate) fn cells(e: &Entry, width: usize) -> String {
    let (mark, what) = match e.id {
        Id::Session(_) if !e.parent => ("  ", e.what.clone()),
        Id::Session(_) => (if e.folded { "▶ " } else { "▼ " }, e.what.clone()),
        Id::Proc(_) => ("  ", format!("└ {}", e.what)),
    };
    let left = format!(
        "{mark}{:>7}  {:>5}  {:>5}  {:>8}  {:<11} ",
        e.pid,
        cpu(e.cpu_tenths),
        mem(e.rss_kib),
        e.up,
        short(&e.port, 11)
    );
    let tag = if e.tag.is_empty() {
        String::new()
    } else {
        format!("  {}", e.tag)
    };
    let room = width
        .saturating_sub(left.chars().count() + tag.chars().count() + 1)
        .max(8);
    let what = short(&what, room);
    let pad =
        width.saturating_sub(left.chars().count() + what.chars().count() + tag.chars().count());
    format!("{left}{what}{}{tag}", " ".repeat(pad))
}

/// Where the selection lands after a rebuild: the same row if it is still
/// there, otherwise the same position.
pub(crate) fn follow(rows: &[Entry], id: Option<Id>, at: usize) -> usize {
    id.and_then(|id| rows.iter().position(|e| e.id == id))
        .unwrap_or(at)
        .min(rows.len().saturating_sub(1))
}

struct Data {
    snap: Snapshot,
    ports: HashMap<u32, Vec<u16>>,
    ports_error: Option<String>,
}

fn load(home: &Path) -> Result<Data> {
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
    Ok(Data {
        snap,
        ports,
        ports_error,
    })
}

fn counts(snap: &Snapshot) -> String {
    let n = snap.sessions.len();
    let p: usize = snap
        .sessions
        .iter()
        .flat_map(|s| &s.jobs)
        .map(|j| j.procs.len())
        .sum();
    format!(
        "{n} session{} · {p} process{}",
        if n == 1 { "" } else { "s" },
        if p == 1 { "" } else { "es" }
    )
}

/// Prints the table, for `dizzi ps` outside a terminal.
pub fn print(home: &Path) -> Result<()> {
    let d = load(home)?;
    let home_dir = std::env::var("HOME").ok();
    let rows = table(
        &d.snap,
        &d.ports,
        home_dir.as_deref(),
        Sort::Tree,
        "",
        &HashSet::new(),
    );
    println!("dizzi · live sessions · {}", counts(&d.snap));
    println!("{}", header().trim_end());
    for e in &rows {
        println!("{}", cells(e, 120).trim_end());
    }
    for (path, e) in &d.snap.broken {
        println!("unreadable record {}: {e}", path.display());
    }
    if let Some(e) = &d.ports_error {
        println!("ports unavailable: {e}");
    }
    Ok(())
}

/// The alternate screen, left on drop (also on an error).
struct Screen;

impl Screen {
    fn enter() -> io::Result<Self> {
        execute!(io::stderr(), terminal::EnterAlternateScreen, cursor::Hide)?;
        Ok(Screen)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        // Nothing to report to while unwinding the view; the terminal is
        // put back as far as it can be.
        let _ = execute!(io::stderr(), cursor::Show, terminal::LeaveAlternateScreen);
    }
}

fn draw(lines: &[Line], width: usize, paint: Option<Palette>) -> io::Result<()> {
    let mut buf: Vec<u8> = Vec::new();
    write!(buf, "\x1b[?2026h")?;
    queue!(buf, cursor::MoveTo(0, 0))?;
    for (i, l) in lines.iter().enumerate() {
        if i > 0 {
            write!(buf, "\r\n")?;
        }
        write!(buf, "{}", l.clone().fit(width).render(paint))?;
        queue!(buf, terminal::Clear(terminal::ClearType::UntilNewLine))?;
    }
    queue!(buf, terminal::Clear(terminal::ClearType::FromCursorDown))?;
    write!(buf, "\x1b[?2026l")?;
    let mut err = io::stderr().lock();
    err.write_all(&buf)?;
    err.flush()
}

fn rule(width: usize) -> Line {
    Line::new().push(Style::Faint, "─".repeat(width))
}

/// A message in the detail pane until the next key.
type Note = (Style, String);

/// What `k` or `K` on the selected row would do.
enum Kill {
    Job(Vec<live::Target>, String),
    Session(Vec<live::Target>, String),
    Refused(String),
}

fn kill_for(d: &Data, e: &Entry, whole_session: bool, home_dir: Option<&str>) -> Kill {
    let s = &d.snap.sessions[e.session];
    match e.job {
        Some(j) if !whole_session => {
            let job = &s.jobs[j];
            Kill::Job(
                live::job_targets(job),
                format!("pid {} ({})", e.pid, short(&one_line(&job.command), 60)),
            )
        }
        _ if s.this => Kill::Refused("This is the current session; /exit ends it.".into()),
        _ => {
            let n: usize = s.jobs.iter().map(|j| j.procs.len()).sum();
            Kill::Session(
                live::session_targets(s),
                format!(
                    "session {} ({}){}",
                    s.record.pid,
                    live::tilde(&s.record.cwd, home_dir),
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

fn detail(d: &Data, e: &Entry, home_dir: Option<&str>) -> (String, String) {
    let s = &d.snap.sessions[e.session];
    let r = &s.record;
    let cwd = live::tilde(&r.cwd, home_dir);
    match e.job {
        None => (
            format!(
                "session {} · {cwd} · {} · up {} · transcript {}",
                r.pid,
                r.model,
                s.proc.elapsed,
                r.session_id.chars().take(8).collect::<String>()
            ),
            r.goal
                .as_deref()
                .map_or("no goal yet".into(), |g| format!("goal: {}", one_line(g))),
        ),
        Some(j) => {
            let job = &s.jobs[j];
            let p = job.procs.iter().find(|p| p.pid == e.pid);
            (
                p.map_or(e.what.clone(), |p| one_line(&p.command)),
                format!(
                    "pid {} · group {} · started by session {} in {cwd} · {} process{} in its group",
                    e.pid,
                    job.pgid,
                    r.pid,
                    job.procs.len(),
                    if job.procs.len() == 1 { "" } else { "es" }
                ),
            )
        }
    }
}

/// The interactive view. What it killed stays in the scrollback.
pub fn view(home: &Path, paint: Option<Palette>) -> Result<()> {
    let _raw = Raw::take()?;
    let screen = Screen::enter()?;
    let home_dir = std::env::var("HOME").ok();
    let hd = home_dir.as_deref();
    let mut d = load(home)?;
    let mut loaded = Instant::now();
    let (mut sort, mut filter, mut filtering) = (Sort::Tree, String::new(), false);
    let mut folded: HashSet<u32> = HashSet::new();
    let (mut at, mut top, mut selected): (usize, usize, Option<Id>) = (0, 0, None);
    let mut confirm: Option<(Vec<live::Target>, String)> = None;
    let mut note: Option<Note> = None;
    let mut done: Vec<String> = Vec::new();
    loop {
        if loaded.elapsed() >= REFRESH && confirm.is_none() {
            d = load(home)?;
            loaded = Instant::now();
        }
        let rows = table(&d.snap, &d.ports, hd, sort, &filter, &folded);
        at = follow(&rows, selected, at);
        selected = rows.get(at).map(|e| e.id);
        let (w, h) = terminal::size().map_or((100, 30), |(w, h)| (w as usize, h as usize));
        let body = h.saturating_sub(CHROME).max(1);
        top = top.min(at).max((at + 1).saturating_sub(body));

        let mut right = counts(&d.snap);
        right.push_str(&format!(" · sort {}", sort.label()));
        if !filter.is_empty() {
            right.push_str(&format!(" · filter \"{filter}\""));
        }
        right.push_str(" · ↻ 1s ");
        let left = " dizzi · live sessions";
        let gap = w.saturating_sub(left.chars().count() + right.chars().count());
        let mut lines = vec![
            Line::new()
                .push(Style::Bold, left)
                .push(Style::Plain, " ".repeat(gap))
                .push(Style::Dim, right),
            rule(w),
            Line::new().push(Style::Dim, header()),
        ];
        if rows.is_empty() {
            let why = if filter.is_empty() {
                "  nothing running"
            } else {
                "  nothing matches the filter"
            };
            lines.push(Line::new().push(Style::Dim, why));
        }
        for (i, e) in rows.iter().enumerate().skip(top).take(body) {
            let text = cells(e, w);
            let style = match (i == at, e.id) {
                (true, _) => Style::Code,
                (false, Id::Session(_)) => Style::Bold,
                (false, Id::Proc(_)) => Style::Plain,
            };
            lines.push(Line::new().push(style, clean(&text)));
        }
        while lines.len() < 3 + body {
            lines.push(Line::new());
        }
        lines.push(rule(w));
        let (d1, d2) = match (&confirm, &note) {
            (Some((_, what)), _) => (
                Line::new().push(Style::Red, format!(" End {what}?")),
                Line::new().push(Style::Plain, " y end it · any other key cancel"),
            ),
            (None, n) => {
                let (a, b) = rows
                    .get(at)
                    .map_or((String::new(), String::new()), |e| detail(&d, e, hd));
                let mut second = Line::new().push(Style::Dim, format!(" {}", clean(&b)));
                if let Some((style, msg)) = n {
                    second = Line::new().push(*style, format!(" {msg}"));
                } else if let Some((path, e)) = d.snap.broken.first() {
                    second = Line::new().push(
                        Style::Yellow,
                        format!(" unreadable record {}: {e}", path.display()),
                    );
                } else if let Some(e) = &d.ports_error {
                    second = Line::new().push(Style::Yellow, format!(" ports unavailable: {e}"));
                }
                (
                    Line::new().push(Style::Plain, format!(" {}", clean(&a))),
                    second,
                )
            }
        };
        lines.extend([d1, d2, rule(w)]);
        lines.push(if filtering {
            Line::new()
                .push(Style::Accent, " / ")
                .push(Style::Plain, filter.clone())
                .push(Style::Accent, "▏")
                .push(Style::Dim, "   Enter keep · Esc clear")
        } else {
            Line::new().push(
                Style::Dim,
                " ↑↓ move   ←→ fold   k kill   K end session   s sort   / filter   q quit",
            )
        });
        draw(&lines, w, paint)?;

        if !event::poll(REFRESH)? {
            continue;
        }
        let k = match event::read()? {
            Event::Key(k) if k.kind != KeyEventKind::Release => k,
            _ => continue,
        };
        let KeyEvent {
            code, modifiers, ..
        } = k;
        let ctrl_c = modifiers.contains(KeyModifiers::CONTROL) && code == KeyCode::Char('c');
        if let Some((targets, what)) = confirm.take() {
            note = Some(if code == KeyCode::Char('y') {
                let r = live::kill(&targets, GRACE);
                outcome(&mut done, r, "ended", &what)
            } else {
                (Style::Dim, "cancelled".into())
            });
            d = load(home)?;
            loaded = Instant::now();
            continue;
        }
        if filtering {
            match code {
                _ if ctrl_c => filtering = false,
                KeyCode::Enter => filtering = false,
                KeyCode::Esc => {
                    filter.clear();
                    filtering = false;
                }
                KeyCode::Backspace => {
                    filter.pop();
                }
                KeyCode::Char(c) if !c.is_control() => filter.push(c),
                _ => {}
            }
            continue;
        }
        note = None;
        let n = rows.len();
        match code {
            _ if ctrl_c => break,
            KeyCode::Esc | KeyCode::Char('q') => break,
            KeyCode::Up if n > 0 => {
                at = at.saturating_sub(1);
                selected = None;
            }
            KeyCode::Down if n > 0 => {
                at = (at + 1).min(n - 1);
                selected = None;
            }
            KeyCode::PageUp if n > 0 => {
                at = at.saturating_sub(body);
                selected = None;
            }
            KeyCode::PageDown if n > 0 => {
                at = (at + body).min(n - 1);
                selected = None;
            }
            KeyCode::Home if n > 0 => {
                at = 0;
                selected = None;
            }
            KeyCode::End if n > 0 => {
                at = n - 1;
                selected = None;
            }
            KeyCode::Left | KeyCode::Right if n > 0 => {
                let pid = d.snap.sessions[rows[at].session].record.pid;
                if code == KeyCode::Left {
                    folded.insert(pid);
                    selected = Some(Id::Session(pid));
                } else {
                    folded.remove(&pid);
                }
            }
            KeyCode::Char('s') => sort = sort.next(),
            KeyCode::Char('/') => filtering = true,
            KeyCode::Char('r') => {
                d = load(home)?;
                loaded = Instant::now();
            }
            KeyCode::Char(c @ ('k' | 'K')) if n > 0 => {
                match kill_for(&d, &rows[at], c == 'K', hd) {
                    Kill::Refused(why) => note = Some((Style::Yellow, why)),
                    Kill::Session(targets, what) => confirm = Some((targets, what)),
                    Kill::Job(targets, what) => {
                        let r = live::kill(&targets, GRACE);
                        note = Some(outcome(&mut done, r, "killed", &what));
                        d = load(home)?;
                        loaded = Instant::now();
                    }
                }
            }
            _ => {}
        }
    }
    drop(screen);
    for l in done {
        eprintln!("{}", Line::new().push(Style::Dim, l).render(paint));
    }
    Ok(())
}

fn outcome(done: &mut Vec<String>, r: Result<()>, verb: &str, what: &str) -> Note {
    let (style, text) = match r {
        Ok(()) => (Style::Green, format!("{verb} {what}")),
        Err(e) => (Style::Red, format!("could not kill {what}: {e:#}")),
    };
    done.push(format!("dizzi: {text}"));
    (style, text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dizzi_loop::live::{LiveJob, LiveSession, Proc, Record};

    fn proc(pid: u32, pgid: u32, cpu: u32, kib: u64, up: &str, cmd: &str) -> Proc {
        Proc {
            pid,
            pgid,
            cpu_tenths: cpu,
            rss_kib: kib,
            elapsed: up.into(),
            started: "t".into(),
            command: cmd.into(),
        }
    }

    fn session(pid: u32, this: bool, cwd: &str, jobs: Vec<LiveJob>) -> LiveSession {
        LiveSession {
            record: Record {
                pid,
                started: "t".into(),
                session_id: "abcdef123456".into(),
                cwd: cwd.into(),
                model: "qwen3:4b".into(),
                goal: Some("start the docs server".into()),
                began: pid as u64,
                jobs: Vec::new(),
            },
            path: format!("{pid}.json").into(),
            proc: proc(pid, pid, 4, 41 * 1024, "00:15", "dizzi run"),
            this,
            jobs,
        }
    }

    fn snap() -> Snapshot {
        let server = LiveJob {
            pgid: 200,
            command: "python3   -m http.server 8765 &".into(),
            running: false,
            group: true,
            procs: vec![proc(
                200,
                200,
                23,
                19 * 1024,
                "00:03",
                "python3 -m http.server 8765",
            )],
        };
        let tests = LiveJob {
            pgid: 300,
            command: "cargo test --workspace".into(),
            running: true,
            group: true,
            procs: vec![
                proc(300, 300, 970, 210 * 1024, "01:12", "/bin/sh -c cargo test"),
                proc(301, 300, 1, 2048, "01:11", "rustc --crate-name x"),
            ],
        };
        Snapshot {
            sessions: vec![
                session(100, true, "/Users/me/api", vec![]),
                session(150, false, "/Users/me/site", vec![server, tests]),
            ],
            ..Default::default()
        }
    }

    fn whats(rows: &[Entry]) -> Vec<String> {
        rows.iter().map(|e| e.what.clone()).collect()
    }

    #[test]
    fn sessions_then_their_processes_with_the_calls_command() {
        let ports = HashMap::from([(200, vec![8765])]);
        let rows = table(
            &snap(),
            &ports,
            Some("/Users/me"),
            Sort::Tree,
            "",
            &HashSet::new(),
        );
        assert_eq!(
            whats(&rows),
            [
                "~/api · qwen3:4b",
                "~/site · qwen3:4b · \"start the docs server\"",
                "python3 -m http.server 8765 &",
                "cargo test --workspace",
                "rustc --crate-name x",
            ]
        );
        assert_eq!(rows[0].tag, "this session");
        assert!(
            cells(&rows[0], 80).starts_with("   "),
            "no fold arrow without processes"
        );
        assert!(cells(&rows[1], 80).starts_with("▼ "));
        assert_eq!(rows[2].port, ":8765");
        assert_eq!(rows[3].tag, "running now");
        assert_eq!(rows[4].tag, "", "only the call's first row is tagged");
    }

    #[test]
    fn columns_line_up_with_the_header_and_fill_the_width() {
        let ports = HashMap::from([(200, vec![8765])]);
        let rows = table(
            &snap(),
            &ports,
            Some("/Users/me"),
            Sort::Tree,
            "",
            &HashSet::new(),
        );
        let row = cells(&rows[2], 100);
        assert_eq!(row.chars().count(), 100);
        let h = header();
        for col in ["PID", "CPU", "MEM", "UP"] {
            // Right-aligned columns end where their header ends.
            let end = h.find(col).unwrap() + col.len();
            assert_ne!(row.chars().nth(end - 1), Some(' '), "{col} in {row:?}");
            assert_eq!(row.chars().nth(end), Some(' '), "{col} in {row:?}");
        }
        assert_eq!(row.find(":8765"), h.find("PORT"));
        assert!(row.contains("└ python3 -m http.server 8765 &"));
        let running = cells(&rows[3], 100);
        assert!(running.ends_with("  running now"), "{running:?}");
    }

    #[test]
    fn a_narrow_terminal_shortens_what_not_the_columns() {
        let rows = table(
            &snap(),
            &HashMap::new(),
            None,
            Sort::Tree,
            "",
            &HashSet::new(),
        );
        let row = cells(&rows[3], 60);
        assert!(
            row.starts_with("      300   97.0   210M     01:12"),
            "{row:?}"
        );
        assert!(row.contains('…') && row.ends_with("running now"), "{row:?}");
    }

    #[test]
    fn sort_by_cpu_keeps_this_session_first() {
        let rows = table(
            &snap(),
            &HashMap::new(),
            None,
            Sort::Cpu,
            "",
            &HashSet::new(),
        );
        assert_eq!(rows[0].tag, "this session");
        assert_eq!(rows[2].pid, 300, "97% first within its session");
    }

    #[test]
    fn filter_keeps_matching_processes_under_their_session() {
        let rows = table(
            &snap(),
            &HashMap::new(),
            None,
            Sort::Tree,
            "HTTP",
            &HashSet::new(),
        );
        assert_eq!(rows.iter().map(|e| e.pid).collect::<Vec<_>>(), [150, 200]);
    }

    #[test]
    fn a_folded_session_hides_its_processes() {
        let rows = table(
            &snap(),
            &HashMap::new(),
            None,
            Sort::Tree,
            "",
            &HashSet::from([150]),
        );
        assert_eq!(rows.len(), 2);
        assert!(rows[1].folded && cells(&rows[1], 80).starts_with("▶ "));
    }

    #[test]
    fn the_selection_follows_its_row_and_clamps_when_it_is_gone() {
        let rows = table(
            &snap(),
            &HashMap::new(),
            None,
            Sort::Tree,
            "",
            &HashSet::new(),
        );
        assert_eq!(follow(&rows, Some(Id::Proc(300)), 0), 3);
        assert_eq!(follow(&rows, Some(Id::Proc(999)), 9), 4);
    }

    #[test]
    fn formats_time_memory_and_cpu() {
        assert_eq!(seconds("01:12"), 72);
        assert_eq!(seconds("2-01:00:00"), 2 * 86_400 + 3600);
        assert_eq!(mem(512), "512K");
        assert_eq!(mem(19 * 1024), "19M");
        assert_eq!(mem(1536 * 1024), "1.5G");
        assert_eq!(cpu(23), "2.3");
    }
}
