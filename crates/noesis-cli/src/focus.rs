//! The REPL's turn view at a terminal ("focus"): while a turn runs, one
//! live box shows its steps, the running one with a spinner and the
//! command's latest output. When the turn ends the box is replaced by one
//! line (the mascot's face, steps, time, cost, whether the last edit was
//! checked) and the answer prints below it, so scrollback keeps the
//! prompts, the one-line turns and the answers, as plain text.
//!
//! `Turn` and `frame` are pure; `Focus` owns the terminal.

use std::io::{self, Write};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use noesis_loop::tools::Live;
use noesis_loop::view::{Event, View};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::mascot::Face;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Plain,
    Bold,
    Dim,
    Faint,
    Accent,
    Green,
    Red,
    Yellow,
}

impl Style {
    fn sgr(self) -> &'static str {
        match self {
            Style::Plain => "",
            Style::Bold => "\x1b[1m",
            Style::Dim => "\x1b[38;5;245m",
            Style::Faint => "\x1b[38;5;240m",
            Style::Accent => "\x1b[1;38;5;149m",
            Style::Green => "\x1b[32m",
            Style::Red => "\x1b[31m",
            Style::Yellow => "\x1b[33m",
        }
    }
}

/// A line of styled spans; its width is what the terminal shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Line(pub Vec<(Style, String)>);

/// Text a terminal shows as typed: tabs as spaces, escapes and other
/// control characters dropped, a `\r`-redrawn line as its last draw.
pub fn clean(s: &str) -> String {
    let s = s.rsplit('\r').find(|p| !p.trim().is_empty()).unwrap_or("");
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => {
                // CSI: ESC [ ... final byte in @..~
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
            }
            '\t' => out.push_str("    "),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

impl Line {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(mut self, style: Style, s: impl Into<String>) -> Self {
        let s = s.into();
        if !s.is_empty() {
            self.0.push((style, s));
        }
        self
    }

    pub fn width(&self) -> usize {
        self.0.iter().map(|(_, s)| s.width()).sum()
    }

    /// At most `max` columns; a cut line ends in `…`.
    pub fn fit(self, max: usize) -> Self {
        if self.width() <= max {
            return self;
        }
        let mut out = Line::new();
        let mut used = 0;
        let budget = max.saturating_sub(1);
        'spans: for (style, s) in self.0 {
            let mut kept = String::new();
            for c in s.chars() {
                let w = c.width().unwrap_or(0);
                if used + w > budget {
                    out = out.push(style, kept);
                    break 'spans;
                }
                used += w;
                kept.push(c);
            }
            out = out.push(style, kept);
        }
        if max > 0 {
            out = out.push(Style::Faint, "…");
        }
        out
    }

    pub fn render(&self, color: bool) -> String {
        let mut s = String::new();
        for (style, text) in &self.0 {
            if color && *style != Style::Plain {
                s.push_str(style.sgr());
                s.push_str(text);
                s.push_str("\x1b[0m");
            } else {
                s.push_str(text);
            }
        }
        s
    }
}

/// The end of `s` that fits in `max` columns, with `…` before it if cut.
fn tail_fit(s: &str, max: usize) -> String {
    if s.width() <= max {
        return s.to_string();
    }
    let mut kept: Vec<char> = Vec::new();
    let mut used = 1;
    for c in s.chars().rev() {
        let w = c.width().unwrap_or(0);
        if used + w > max {
            break;
        }
        used += w;
        kept.push(c);
    }
    std::iter::once('…').chain(kept.into_iter().rev()).collect()
}

pub fn duration(d: Duration) -> String {
    let s = d.as_secs_f64();
    if s < 10.0 {
        format!("{s:.1}s")
    } else if s < 60.0 {
        format!("{}s", s as u64)
    } else {
        format!("{}m{:02}s", s as u64 / 60, s as u64 % 60)
    }
}

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

fn spinner(since: Duration) -> &'static str {
    SPINNER[(since.as_millis() / 80) as usize % SPINNER.len()]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    Running,
    Done,
    Failed,
    /// Text the model wrote between calls.
    Said,
    /// A line from noesis itself.
    Note,
}

#[derive(Debug, Clone, PartialEq)]
struct Step {
    mark: Mark,
    text: String,
    detail: String,
    started: Instant,
    took: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq)]
enum Doing {
    Waiting,
    Thinking,
    Calling(String),
    Writing,
    Running,
}

/// What a running turn has shown so far.
#[derive(Debug, Clone)]
pub struct Turn {
    started: Instant,
    steps: Vec<Step>,
    /// Model text not yet followed by a call.
    text: String,
    doing: Doing,
    /// noesis's own lines, kept for the turn's summary.
    pub notes: Vec<String>,
}

impl Turn {
    pub fn new(now: Instant) -> Self {
        Self {
            started: now,
            steps: Vec::new(),
            text: String::new(),
            doing: Doing::Waiting,
            notes: Vec::new(),
        }
    }

    /// Calls run so far.
    pub fn calls(&self) -> usize {
        self.steps
            .iter()
            .filter(|s| matches!(s.mark, Mark::Done | Mark::Failed | Mark::Running))
            .count()
    }

    pub fn elapsed(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.started)
    }

    fn step(&mut self, mark: Mark, text: String, detail: String, now: Instant) {
        self.steps.push(Step {
            mark,
            text,
            detail,
            started: now,
            took: None,
        });
    }

    /// Text followed by something else becomes a step of its own.
    fn settle_text(&mut self, now: Instant) {
        let first = self
            .text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(clean);
        if let Some(first) = first {
            self.step(Mark::Said, first, String::new(), now);
        }
        self.text.clear();
    }

    pub fn apply(&mut self, e: Event, now: Instant) {
        match e {
            Event::Text(t) => {
                self.text.push_str(&t);
                self.doing = Doing::Writing;
            }
            Event::Thinking => self.doing = Doing::Thinking,
            Event::Calling(name) => {
                self.settle_text(now);
                self.doing = Doing::Calling(name);
            }
            Event::ServerCall { name, what } => {
                self.settle_text(now);
                self.step(
                    Mark::Done,
                    format!("{name} {}", clean(&what)),
                    String::new(),
                    now,
                );
            }
            Event::Retry(why) => {
                self.text.clear();
                self.step(
                    Mark::Note,
                    format!("the stream broke ({why}); sending the request again"),
                    String::new(),
                    now,
                );
            }
            Event::ResponseEnd => self.doing = Doing::Waiting,
            Event::ToolStart { name, label } => {
                self.settle_text(now);
                let label = clean(label.lines().next().unwrap_or_default());
                self.step(Mark::Running, format!("{name} {label}"), String::new(), now);
                self.doing = Doing::Running;
            }
            Event::ToolEnd { ok, summary, error } => {
                if let Some(s) = self
                    .steps
                    .iter_mut()
                    .rev()
                    .find(|s| s.mark == Mark::Running)
                {
                    s.mark = if ok { Mark::Done } else { Mark::Failed };
                    s.detail = clean(if summary.is_empty() {
                        error.as_deref().unwrap_or_default()
                    } else {
                        &summary
                    });
                    s.took = Some(now.saturating_duration_since(s.started));
                }
                self.doing = Doing::Waiting;
            }
            Event::Note(n) => {
                self.settle_text(now);
                self.step(Mark::Note, clean(&n), String::new(), now);
                self.notes.push(n);
            }
        }
    }
}

/// A finished step's detail: a diff stat in green and red, else dim.
fn detail(d: &str) -> Line {
    let stat = !d.is_empty()
        && d.split(' ').all(|w| {
            (w.starts_with('+') || w.starts_with('-')) && w[1..].chars().all(|c| c.is_ascii_digit())
        });
    if !stat {
        return Line::new().push(Style::Dim, d);
    }
    let mut l = Line::new();
    for (i, w) in d.split(' ').enumerate() {
        if i > 0 {
            l = l.push(Style::Plain, " ");
        }
        let style = if w.starts_with('+') {
            Style::Green
        } else {
            Style::Red
        };
        l = l.push(style, w);
    }
    l
}

fn step_line(s: &Step, now: Instant, inner: usize) -> Line {
    let (mark, style) = match s.mark {
        Mark::Running => (
            spinner(now.saturating_duration_since(s.started)),
            Style::Accent,
        ),
        Mark::Done => ("✓", Style::Green),
        Mark::Failed => ("✗", Style::Red),
        Mark::Said => ("»", Style::Faint),
        Mark::Note => ("!", Style::Yellow),
    };
    let text_style = match s.mark {
        Mark::Running => Style::Bold,
        Mark::Said => Style::Dim,
        _ => Style::Plain,
    };
    let time = match (s.mark, s.took) {
        (Mark::Running, _) => duration(now.saturating_duration_since(s.started)),
        (_, Some(t)) if t >= Duration::from_millis(500) => duration(t),
        _ => String::new(),
    };
    let mut left = Line::new()
        .push(style, mark)
        .push(Style::Plain, " ")
        .push(text_style, s.text.clone());
    if !s.detail.is_empty() {
        left = left.push(Style::Plain, "  ");
        left.0.extend(detail(&s.detail).0);
    }
    if time.is_empty() {
        return left.fit(inner);
    }
    let room = inner.saturating_sub(time.width() + 2);
    let left = left.fit(room);
    let pad = inner - left.width() - time.width();
    let mut l = left.push(Style::Plain, " ".repeat(pad));
    l.0.push((Style::Faint, time));
    l
}

/// The last `n` lines of a command's output with something on them.
fn live_lines(live: &str, n: usize) -> Vec<String> {
    let mut v: Vec<String> = live
        .lines()
        .rev()
        .map(clean)
        .filter(|l| !l.trim().is_empty())
        .take(n)
        .collect();
    v.reverse();
    v
}

/// The live box for `turn`, `width` columns wide at most and `rows` high.
pub fn frame(turn: &Turn, live: &str, now: Instant, width: usize, rows: usize) -> Vec<Line> {
    let box_w = width.saturating_sub(1).clamp(24, 110);
    let inner = box_w - 4;
    let mut tail: Vec<Line> = Vec::new();
    let since = turn.elapsed(now);
    match &turn.doing {
        Doing::Running => {
            for l in live_lines(live, 3) {
                tail.push(Line::new().push(Style::Faint, format!("  {}", tail_fit(&l, inner - 2))));
            }
        }
        Doing::Writing => {
            let lines: Vec<&str> = turn
                .text
                .lines()
                .rev()
                .filter(|l| !l.trim().is_empty())
                .take(2)
                .collect();
            for l in lines.into_iter().rev() {
                tail.push(Line::new().push(Style::Plain, tail_fit(&clean(l), inner)));
            }
        }
        doing => {
            let what = match doing {
                Doing::Thinking => "thinking".to_string(),
                Doing::Calling(name) => format!("writing a {name} call"),
                _ => "waiting for the model".to_string(),
            };
            tail.push(
                Line::new()
                    .push(Style::Accent, spinner(since))
                    .push(Style::Dim, format!(" {what}")),
            );
        }
    }
    let footer = Line::new().push(
        Style::Faint,
        "ctrl-c interrupts · what you type waits for the turn",
    );
    // Borders, the tail and the footer first; the steps get what is left,
    // newest kept.
    let room = rows.saturating_sub(3 + tail.len()).max(1);
    let mut body: Vec<Line> = Vec::new();
    let shown = turn.steps.len().min(room);
    let hidden = turn.steps.len() - shown;
    let shown = if hidden > 0 {
        shown.saturating_sub(1)
    } else {
        shown
    };
    let hidden = turn.steps.len() - shown;
    if hidden > 0 {
        body.push(Line::new().push(Style::Faint, format!("… {hidden} earlier")));
    }
    for s in &turn.steps[turn.steps.len() - shown..] {
        body.push(step_line(s, now, inner));
    }
    body.extend(tail);
    body.push(footer);

    let left = Line::new()
        .push(Style::Accent, Face::Busy.glyph())
        .push(Style::Dim, " now");
    let calls = turn.calls();
    let right = Line::new().push(
        Style::Dim,
        format!(
            "{} · {}",
            match calls {
                1 => "1 step".to_string(),
                n => format!("{n} steps"),
            },
            duration(since)
        ),
    );
    let fill = box_w.saturating_sub(left.width() + right.width() + 8);
    let mut top = Line::new().push(Style::Faint, "╭─ ");
    top.0.extend(left.0);
    top = top.push(Style::Faint, format!(" {} ", "─".repeat(fill)));
    top.0.extend(right.0);
    top = top.push(Style::Faint, " ─╮");
    let mut out = vec![top.fit(box_w)];
    for l in body {
        let l = l.fit(inner);
        let pad = inner - l.width();
        let mut row = Line::new().push(Style::Faint, "│ ");
        row.0.extend(l.0);
        out.push(
            row.push(Style::Plain, " ".repeat(pad))
                .push(Style::Faint, " │"),
        );
    }
    out.push(Line::new().push(Style::Faint, format!("╰{}╯", "─".repeat(box_w - 2))));
    out
}

/// `text` wrapped at spaces to `width` columns, so the terminal does not
/// break words. A wrapped list item or indented line keeps its indent;
/// code blocks are left as they are.
pub fn wrap(text: &str, width: usize) -> String {
    let width = width.max(20);
    let mut out = Vec::new();
    let mut code = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            code = !code;
        }
        if code || line.width() <= width {
            out.push(line.to_string());
            continue;
        }
        let lead = line.len() - line.trim_start().len();
        let rest = &line[lead..];
        let marker = rest
            .split_once(' ')
            .map(|(m, _)| m)
            .filter(|m| {
                matches!(*m, "-" | "*" | "+")
                    || (m.ends_with('.') && m[..m.len() - 1].chars().all(|c| c.is_ascii_digit()))
            })
            .map_or(0, |m| m.len() + 1);
        let indent = " ".repeat(lead + marker);
        let mut row = line[..lead].to_string();
        let mut row_w = lead;
        let mut empty = true;
        for word in rest.split(' ') {
            let w = word.width();
            if !empty && row_w + 1 + w > width {
                out.push(std::mem::replace(&mut row, indent.clone()));
                row_w = indent.len();
                empty = true;
            }
            if !empty {
                row.push(' ');
                row_w += 1;
            }
            row.push_str(word);
            row_w += w;
            empty = false;
        }
        out.push(row);
    }
    out.join("\n")
}

/// How a finished turn is remembered on screen.
pub struct Summary<'a> {
    pub face: Face,
    pub calls: usize,
    pub took: Duration,
    /// The turn's cost, e.g. `~$0.06`.
    pub cost: &'a str,
    pub context: &'a str,
    pub session: &'a str,
    pub verdict: &'a str,
}

pub fn summary_line(s: &Summary) -> Line {
    let mut parts = vec![
        match s.calls {
            1 => "1 step".to_string(),
            n => format!("{n} steps"),
        },
        duration(s.took),
        s.cost.to_string(),
        format!("ctx {}", s.context),
        format!("session {}", s.session),
    ];
    if !s.verdict.is_empty() {
        parts.push(s.verdict.to_string());
    }
    let verdict_style = match s.face {
        Face::Verified => Style::Green,
        Face::Unverified | Face::Stopped => Style::Yellow,
        _ => Style::Dim,
    };
    let last = (!s.verdict.is_empty()).then(|| parts.pop()).flatten();
    let mut l = Line::new()
        .push(Style::Accent, s.face.glyph())
        .push(Style::Dim, format!(" {}", parts.join(" · ")));
    if let Some(v) = last {
        l = l.push(Style::Dim, " · ").push(verdict_style, v);
    }
    l
}

/// What `Focus::end` hands back.
pub struct Finished {
    pub calls: usize,
    pub took: Duration,
    pub notes: Vec<String>,
}

struct Inner {
    turn: Option<Turn>,
    /// The width of each row drawn, to move back over them.
    drawn: Vec<usize>,
    live: Live,
    color: bool,
}

/// The live box at a terminal. Cloned into the agent as its `View`; a
/// ticker redraws it so spinners and times move while a call runs.
#[derive(Clone)]
pub struct Focus(Arc<Mutex<Inner>>);

fn size() -> (usize, usize) {
    match crossterm::terminal::size() {
        Ok((w, h)) if w > 0 && h > 0 => (w as usize, h as usize),
        _ => (80, 24),
    }
}

impl Inner {
    /// Moves back over what was drawn and clears it.
    fn erase(&mut self, out: &mut String, width: usize) {
        // A narrower terminal rewrapped the rows.
        let rows: usize = self.drawn.iter().map(|w| w.div_ceil(width).max(1)).sum();
        if rows > 0 {
            out.push_str(&format!("\x1b[{rows}A"));
        }
        out.push_str("\r\x1b[J");
        self.drawn.clear();
    }

    fn redraw(&mut self) {
        let Some(turn) = &self.turn else {
            return;
        };
        let (width, height) = size();
        let lines = frame(
            turn,
            &self.live.text(),
            Instant::now(),
            width,
            height.saturating_sub(2).min(24),
        );
        // One write, inside synchronized output where the terminal has it.
        let mut s = String::from("\x1b[?2026h");
        self.erase(&mut s, width);
        for l in &lines {
            s.push_str(&l.render(self.color));
            s.push_str("\r\n");
            self.drawn.push(l.width());
        }
        s.push_str("\x1b[?2026l");
        let mut out = io::stdout().lock();
        let _ = out.write_all(s.as_bytes());
        let _ = out.flush();
    }
}

impl Focus {
    pub fn new(live: Live, color: bool) -> Self {
        let f = Focus(Arc::new(Mutex::new(Inner {
            turn: None,
            drawn: Vec::new(),
            live,
            color,
        })));
        let weak: Weak<Mutex<Inner>> = Arc::downgrade(&f.0);
        thread::spawn(move || loop {
            thread::sleep(Duration::from_millis(80));
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if let Ok(mut i) = inner.lock() {
                i.redraw();
            };
        });
        f
    }

    pub fn color(&self) -> bool {
        self.0.lock().map(|i| i.color).unwrap_or(false)
    }

    pub fn begin(&self) {
        if let Ok(mut i) = self.0.lock() {
            i.turn = Some(Turn::new(Instant::now()));
            i.drawn.clear();
            let mut out = io::stdout().lock();
            let _ = out.write_all(b"\x1b[?25l");
            drop(out);
            i.redraw();
        }
    }

    /// Takes the box off the screen and returns what the turn did.
    pub fn end(&self) -> Finished {
        let Ok(mut i) = self.0.lock() else {
            return Finished {
                calls: 0,
                took: Duration::ZERO,
                notes: Vec::new(),
            };
        };
        let (width, _) = size();
        let mut s = String::new();
        i.erase(&mut s, width);
        s.push_str("\x1b[?25h");
        let mut out = io::stdout().lock();
        let _ = out.write_all(s.as_bytes());
        let _ = out.flush();
        let turn = i.turn.take();
        match turn {
            Some(t) => Finished {
                calls: t.calls(),
                took: t.elapsed(Instant::now()),
                notes: t.notes,
            },
            None => Finished {
                calls: 0,
                took: Duration::ZERO,
                notes: Vec::new(),
            },
        }
    }

    pub fn view(&self) -> Box<dyn View> {
        Box::new(self.clone())
    }
}

impl View for Focus {
    fn show(&mut self, e: Event) {
        let Ok(mut i) = self.0.lock() else {
            return;
        };
        match i.turn.as_mut() {
            Some(t) => t.apply(e, Instant::now()),
            // Outside a turn (none today) a line is printed as it is.
            None => {
                if let Event::Note(n) = e {
                    println!("{n}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|l| l.render(false)).collect()
    }

    #[test]
    fn lines_fit_their_width_and_drop_escapes() {
        let l = Line::new()
            .push(Style::Plain, "abcdef")
            .push(Style::Dim, "ghij");
        assert_eq!(l.clone().fit(10).render(false), "abcdefghij");
        assert_eq!(l.clone().fit(5).render(false), "abcd…");
        assert_eq!(l.fit(5).width(), 5);
        assert_eq!(clean("\x1b[32mok\x1b[0m\tdone"), "ok    done");
        assert_eq!(clean("[10%]\r[50%]\r[100%]"), "[100%]");
        assert_eq!(tail_fit("abcdefgh", 4), "…fgh");
        assert_eq!(
            Line::new().push(Style::Green, "+4").render(true),
            "\x1b[32m+4\x1b[0m"
        );
    }

    fn turn_at(t0: Instant) -> Turn {
        let mut t = Turn::new(t0);
        let ms = |n| t0 + Duration::from_millis(n);
        t.apply(Event::Thinking, ms(10));
        t.apply(Event::Text("I'll read the file first.\n".into()), ms(500));
        t.apply(Event::Calling("read_file".into()), ms(600));
        t.apply(Event::ResponseEnd, ms(700));
        t.apply(
            Event::ToolStart {
                name: "read_file".into(),
                label: "src/orders.py".into(),
            },
            ms(800),
        );
        t.apply(
            Event::ToolEnd {
                ok: true,
                summary: "84 lines".into(),
                error: None,
            },
            ms(900),
        );
        t.apply(
            Event::ToolStart {
                name: "edit_file".into(),
                label: "src/orders.py".into(),
            },
            ms(1000),
        );
        t.apply(
            Event::ToolEnd {
                ok: true,
                summary: "+4 -2".into(),
                error: None,
            },
            ms(1100),
        );
        t.apply(
            Event::ToolStart {
                name: "bash".into(),
                label: "pytest -q tests/".into(),
            },
            ms(1200),
        );
        t
    }

    #[test]
    fn the_box_shows_the_steps_the_running_call_and_its_output() {
        let t0 = Instant::now();
        let t = turn_at(t0);
        assert_eq!(t.calls(), 3);
        let f = text(&frame(
            &t,
            "tests/test_orders.py ....\n\ncollecting 36 of 38\n",
            t0 + Duration::from_millis(3000),
            60,
            20,
        ));
        let want = [
            "╭─ [o_o] now ──────────────────────────── 3 steps · 3.0s ─╮",
            "│ » I'll read the file first.                             │",
            "│ ✓ read_file src/orders.py  84 lines                     │",
            "│ ✓ edit_file src/orders.py  +4 -2                        │",
            "│ ⠹ bash pytest -q tests/                            1.8s │",
            "│   tests/test_orders.py ....                             │",
            "│   collecting 36 of 38                                   │",
            "│ ctrl-c interrupts · what you type waits for the turn    │",
            "╰─────────────────────────────────────────────────────────╯",
        ];
        assert_eq!(f, want, "\n{}", f.join("\n"));
        for l in &f {
            assert_eq!(l.width(), 59, "{l}");
        }
    }

    #[test]
    fn a_long_turn_keeps_its_newest_steps_in_a_short_terminal() {
        let t0 = Instant::now();
        let mut t = Turn::new(t0);
        for i in 0..30 {
            t.apply(
                Event::ToolStart {
                    name: "read_file".into(),
                    label: format!("f{i}.rs"),
                },
                t0,
            );
            t.apply(
                Event::ToolEnd {
                    ok: i % 2 == 0,
                    summary: String::new(),
                    error: Some("no such file".into()),
                },
                t0,
            );
        }
        t.apply(Event::Text("Writing the answer now".into()), t0);
        let f = text(&frame(&t, "", t0, 50, 10));
        assert_eq!(f.len(), 10, "\n{}", f.join("\n"));
        assert!(f[1].contains("… 25 earlier"), "{}", f[1]);
        assert!(
            f[6].contains("✗ read_file f29.rs  no such file"),
            "{}",
            f[6]
        );
        assert!(f[7].contains("Writing the answer now"), "{}", f[7]);
    }

    #[test]
    fn answers_wrap_at_spaces_and_keep_list_indents() {
        assert_eq!(wrap("short line", 40), "short line");
        assert_eq!(
            wrap("one two three four five six seven eight nine ten", 20),
            "one two three four\nfive six seven eight\nnine ten"
        );
        assert_eq!(
            wrap("- first item has quite a few words in it", 20),
            "- first item has\n  quite a few words\n  in it"
        );
        assert_eq!(
            wrap("12. numbered item that wraps around", 20),
            "12. numbered item\n    that wraps\n    around"
        );
        let code = "```\nlet a_very_long_line_of_code = call(argument_one, argument_two);\n```";
        assert_eq!(wrap(code, 20), code);
        assert_eq!(
            wrap("averyveryverylongwordthatcannotbreak ok", 20),
            "averyveryverylongwordthatcannotbreak\nok"
        );
    }

    #[test]
    fn notes_stay_for_the_summary_and_a_turn_is_one_line_after() {
        let t0 = Instant::now();
        let mut t = Turn::new(t0);
        t.apply(Event::Text("Done.".into()), t0);
        t.apply(Event::Note("noesis gate: no check ran".into()), t0);
        assert_eq!(t.notes, ["noesis gate: no check ran"]);
        let f = text(&frame(&t, "", t0, 60, 20));
        assert!(f[1].contains("» Done."), "{}", f[1]);
        assert!(f[2].contains("! noesis gate: no check ran"), "{}", f[2]);
        let s = summary_line(&Summary {
            face: Face::Verified,
            calls: 6,
            took: Duration::from_secs(19),
            cost: "~$0.06",
            context: "46.0k",
            session: "~$0.21",
            verdict: "verified",
        });
        assert_eq!(
            s.render(false),
            "[^_^] 6 steps · 19s · ~$0.06 · ctx 46.0k · session ~$0.21 · verified"
        );
    }
}
