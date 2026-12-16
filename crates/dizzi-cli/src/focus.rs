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

use dizzi_loop::tools::Live;
use dizzi_loop::view::{Event, View};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::gutter::{self, Composer, Ui};
use crate::mascot::Face;
use crate::theme::Palette;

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
    /// Inline code in an answer: a highlighted span.
    Code,
    /// A URL in an answer: underlined, and a hyperlink (OSC 8) to its own
    /// text, so it stays visible where a terminal cannot open hyperlinks.
    Link,
    /// Italic or struck text in an answer, maybe bold too (`Style::text`).
    Em(Em),
    /// A level 1 or 2 heading in an answer.
    Heading,
    /// Not text: a line that ends in it is painted, out to the terminal's
    /// edge, in this band's color (`Line::band`).
    Band(Band),
}

/// A line's background in the gutter view, painted with an erase to the
/// end of the line rather than written spaces, so a copy of the line takes
/// no trailing spaces and a narrower terminal never wraps it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Band {
    /// A prompt the human sent.
    You,
    /// A line of a code block.
    Code,
    /// An added and a removed line of a diff.
    Add,
    Del,
}

/// Emphasis in an answer's text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Em {
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
}

impl Style {
    /// Text with emphasis `e`: `Plain` or `Bold` when it is only that.
    pub fn text(e: Em) -> Style {
        match e {
            Em {
                italic: false,
                strike: false,
                bold,
            } => {
                if bold {
                    Style::Bold
                } else {
                    Style::Plain
                }
            }
            e => Style::Em(e),
        }
    }

    /// The style made bold, where text can be (a table's header).
    pub fn bold(self) -> Style {
        match self {
            Style::Plain => Style::Bold,
            Style::Em(e) => Style::text(Em { bold: true, ..e }),
            s => s,
        }
    }
}

impl Style {
    /// The escape that starts this style in palette `p`; empty for plain
    /// text, which keeps the terminal's own colors.
    fn sgr(self, p: &Palette) -> String {
        let t = p.theme;
        let params = match self {
            Style::Plain => return String::new(),
            Style::Bold => "1".to_string(),
            Style::Dim => p.fg(t.dim),
            Style::Faint => p.fg(t.faint),
            Style::Accent => format!("1;{}", p.fg(t.accent)),
            Style::Green => p.fg(t.ok),
            Style::Red => p.fg(t.err),
            Style::Yellow => p.fg(t.warn),
            Style::Code => format!("{};{}", p.fg(t.code_fg), p.bg(t.code_bg)),
            Style::Link => "4".to_string(),
            Style::Heading => format!("1;{}", p.fg(t.heading)),
            Style::Band(_) => return String::new(),
            Style::Em(e) => {
                let mut v = Vec::new();
                if e.bold {
                    v.push("1");
                }
                if e.italic {
                    v.push("3");
                }
                if e.strike {
                    v.push("9");
                }
                if v.is_empty() {
                    return String::new();
                }
                v.join(";")
            }
        };
        format!("\x1b[{params}m")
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

    /// The line's spans, in order.
    pub fn spans(&self) -> impl Iterator<Item = (Style, &str)> {
        self.0.iter().map(|(st, s)| (*st, s.as_str()))
    }

    /// `other`'s spans after these.
    pub fn push_line(mut self, other: Line) -> Self {
        self.0.extend(other.0);
        self
    }

    /// The line painted in band `b` out to the terminal's edge.
    pub fn band(mut self, b: Band) -> Self {
        self.0.push((Style::Band(b), String::new()));
        self
    }

    /// The band the line is painted in, if any.
    pub fn fill(&self) -> Option<Band> {
        match self.0.last() {
            Some((Style::Band(b), _)) => Some(*b),
            _ => None,
        }
    }

    /// At most `max` columns; a cut line ends in `…`.
    pub fn fit(self, max: usize) -> Self {
        if self.width() <= max {
            return self;
        }
        let fill = self.fill();
        let mut out = Line::new();
        let mut used = 0;
        let budget = max.saturating_sub(1);
        'spans: for (style, s) in self.0 {
            let mut kept = String::new();
            for c in s.chars() {
                let w = c.width().unwrap_or(0);
                if used + w > budget {
                    // Half a URL is not a link.
                    let style = if style == Style::Link {
                        Style::Plain
                    } else {
                        style
                    };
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
        match fill {
            Some(b) => out.band(b),
            None => out,
        }
    }

    /// The line as the terminal is sent it: styled in `paint`, or plain
    /// text without one.
    pub fn render(&self, paint: Option<Palette>) -> String {
        // A banded line sets its background first, sets it again after
        // each span's reset, and ends by erasing to the edge in it.
        let bg = match (paint, self.fill()) {
            (Some(p), Some(b)) => format!("\x1b[{}m", p.bg(band_color(p.theme, b))),
            _ => String::new(),
        };
        let mut s = bg.clone();
        for (style, text) in &self.0 {
            if let Style::Band(_) = style {
                continue;
            }
            let sgr = paint.map(|p| style.sgr(&p)).unwrap_or_default();
            if paint.is_some() && *style == Style::Link {
                s.push_str(&format!(
                    "\x1b]8;;{text}\x1b\\{sgr}{text}\x1b[0m{bg}\x1b]8;;\x1b\\"
                ));
            } else if !sgr.is_empty() {
                s.push_str(&sgr);
                s.push_str(text);
                s.push_str("\x1b[0m");
                s.push_str(&bg);
            } else {
                s.push_str(text);
            }
        }
        if !bg.is_empty() {
            s.push_str("\x1b[K\x1b[0m");
        }
        s
    }
}

/// The color a band is painted in.
fn band_color(t: &crate::theme::Theme, b: Band) -> crate::theme::Rgb {
    match b {
        Band::You => t.you_bg,
        Band::Code => t.code_bg,
        Band::Add => t.add_bg,
        Band::Del => t.del_bg,
    }
}

/// The end of `s` that fits in `max` columns, with `…` before it if cut.
pub(crate) fn tail_fit(s: &str, max: usize) -> String {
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

pub(crate) fn spinner(since: Duration) -> &'static str {
    SPINNER[(since.as_millis() / 80) as usize % SPINNER.len()]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mark {
    Running,
    Done,
    Failed,
    /// Text the model wrote between calls.
    Said,
    /// A line from dizzi itself.
    Note,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Step {
    pub(crate) mark: Mark,
    pub(crate) text: String,
    pub(crate) detail: String,
    pub(crate) started: Instant,
    pub(crate) took: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Doing {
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
    pub(crate) steps: Vec<Step>,
    /// Model text not yet followed by a call.
    text: String,
    pub(crate) doing: Doing,
    /// dizzi's own lines, kept for the turn's summary.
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
pub(crate) fn detail(d: &str) -> Line {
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
pub(crate) fn live_lines(live: &str, n: usize) -> Vec<String> {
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

/// How many rows the live box may take in a terminal `height` rows tall:
/// two thirds of it, at least 12 and at most 60, and never more than the
/// terminal less two rows, so it fits without scrolling.
pub fn box_rows(height: usize) -> usize {
    (height * 2 / 3).clamp(12, 60).min(height.saturating_sub(2))
}

/// Lines of tail a box `rows` high gives a running command's output (a
/// quarter of it, 3 to 12) and the model's text (an eighth, 2 to 6).
fn tail_rows(rows: usize) -> (usize, usize) {
    ((rows / 4).clamp(3, 12), (rows / 8).clamp(2, 6))
}

/// The live box for `turn`, `width` columns wide at most and `rows` high,
/// with the index of the step its window starts at (0 when none dropped).
pub fn frame(
    turn: &Turn,
    live: &str,
    now: Instant,
    width: usize,
    rows: usize,
) -> (Vec<Line>, usize) {
    let box_w = width.saturating_sub(1).clamp(24, 110);
    let inner = box_w - 4;
    let mut tail: Vec<Line> = Vec::new();
    let since = turn.elapsed(now);
    let (run_tail, write_tail) = tail_rows(rows);
    match &turn.doing {
        Doing::Running => {
            for l in live_lines(live, run_tail) {
                tail.push(Line::new().push(Style::Faint, format!("  {}", tail_fit(&l, inner - 2))));
            }
        }
        Doing::Writing => {
            let lines: Vec<&str> = turn
                .text
                .lines()
                .rev()
                .filter(|l| !l.trim().is_empty())
                .take(write_tail)
                .collect();
            for l in lines.into_iter().rev() {
                let text = crate::markdown::plain(&clean(l));
                tail.push(Line::new().push(Style::Plain, tail_fit(&text, inner)));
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
    let first = turn.steps.len() - shown;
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
    (out, first)
}

/// The lines to print once for steps `from..to` of `turn`, in the order
/// they ran, fitted to `width` columns: what the box pruned, so scrollback
/// keeps a turn's whole path. A still running step prints cut short, at
/// its last duration. Notes are skipped; they print after the turn.
pub fn spill_rows(turn: &Turn, from: usize, to: usize, width: usize, now: Instant) -> Vec<Line> {
    let width = width.max(1);
    let end = to.min(turn.steps.len());
    let mut out = Vec::new();
    for s in &turn.steps[from.min(end)..end] {
        if s.mark == Mark::Note {
            continue;
        }
        let l = match s.mark {
            // The step left the box while still running (an interrupt): no
            // spinner, its mark says it was cut short.
            Mark::Running => {
                let took = now.saturating_duration_since(s.started);
                Line::new()
                    .push(Style::Yellow, "!")
                    .push(Style::Plain, " ")
                    .push(Style::Plain, s.text.clone())
                    .push(Style::Plain, "  ")
                    .push(Style::Faint, duration(took))
            }
            _ => step_line(s, now, width),
        };
        // One row per spilled step: too long for the width is cut, not
        // wrapped, so the count of steps and rows stays in step.
        out.push(l.fit(width));
    }
    out
}

/// `text` wrapped at spaces to `width` columns, so the terminal does not
/// break words. A wrapped list item or indented line keeps its indent;
/// code blocks are left as they are.
pub fn wrap(text: &str, width: usize) -> String {
    let width = width.max(20);
    let mut out = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    let fenced = crate::markdown::fences(&lines);
    for (line, f) in lines.into_iter().zip(fenced) {
        if f != crate::markdown::Fenced::No || line.width() <= width {
            out.push(line.to_string());
            continue;
        }
        let lead = line.len() - line.trim_start().len();
        let rest = &line[lead..];
        let marker = marker_len(rest);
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

/// The width of a list marker (`- `, `* `, `+ `, `12. `, `12) `) at the
/// start of `rest`, which wrapped lines are indented past; 0 if there is none.
fn marker_len(rest: &str) -> usize {
    crate::markdown::item(rest).map_or(0, |it| it.marker.len() + 1)
}

/// The bullet a list item at each depth shows, cycling past the last.
const BULLETS: [&str; 3] = ["•", "◦", "▪"];

/// An answer as a color terminal shows it, each block (`markdown::blocks`)
/// laid out like a preview and wrapped at spaces to `width` by what is
/// visible, as `wrap` does; a styled phrase that wraps keeps its style.
/// Headings lose their `#`s (levels 1 and 2 colored, deeper ones bold),
/// rules span the width, quotes keep a bar per depth on every line, list
/// items show a dimmed bullet per depth or their number right-aligned
/// within their list (a task its box instead of a bullet), footnotes show
/// as `[n]`, and tables are drawn as aligned columns. Code blocks are left
/// as written, their fences dimmed.
pub fn answer(text: &str, width: usize) -> Vec<Line> {
    answer_with(text, width, &CLASSIC)
}

/// How an answer's blocks are drawn: what differs between the classic view
/// and the gutter view (`gutter.rs`).
pub struct Look {
    /// Tables as columns without `│`, each row a record when they do not
    /// fit (`plain_table`); else `table`.
    pub plain_tables: bool,
    /// A rule under a level 1 or 2 heading.
    pub heading_rule: bool,
    /// The style of a list's bullets and numbers.
    pub bullet: Style,
}

/// The classic view's look.
pub const CLASSIC: Look = Look {
    plain_tables: false,
    heading_rule: false,
    bullet: Style::Dim,
};

/// `answer`, drawn in `look`.
pub fn answer_with(text: &str, width: usize, look: &Look) -> Vec<Line> {
    use crate::markdown::{self, Block};
    let width = width.max(20);
    let lines: Vec<&str> = text.lines().collect();
    let (blocks, notes) = markdown::blocks(&lines);
    let spans = |s: &str| markdown::spans_in(s, &notes);
    let pad = |n: usize| vec![(Style::Plain, " ".repeat(n))];
    let mut out = Vec::new();
    for block in blocks {
        match block {
            Block::Fence(l) => out.push(Line::new().push(Style::Faint, l)),
            Block::Code(l) => out.push(Line::new().push(Style::Plain, l)),
            Block::Heading { level, text } => {
                let style = |s: Style| match s {
                    Style::Code | Style::Link | Style::Dim => s,
                    _ if level <= 2 => Style::Heading,
                    s => s.bold(),
                };
                let body: Vec<_> = spans(text)
                    .into_iter()
                    .map(|(s, t)| (style(s), t))
                    .collect();
                let rows = wrap_spans(&[], &body, width, &[]);
                let under = rows.iter().map(Line::width).max().unwrap_or(0);
                out.extend(rows);
                if look.heading_rule && level <= 2 && under > 0 {
                    out.push(Line::new().push(Style::Faint, "─".repeat(under)));
                }
            }
            Block::Rule => out.push(Line::new().push(Style::Faint, "─".repeat(width))),
            Block::Quote { depth, text } => {
                let bar = vec![(Style::Faint, "│ ".repeat(depth))];
                let body: Vec<_> = spans(text)
                    .into_iter()
                    .map(|(s, t)| (if s == Style::Plain { Style::Dim } else { s }, t))
                    .collect();
                out.extend(wrap_spans(&bar, &body, width, &bar));
            }
            Block::Item { item, at, task } => {
                let mut head = pad(item.lead + at.pad);
                let marker = match task {
                    _ if item.ordered() => Some(item.marker),
                    None => Some(BULLETS[at.depth % BULLETS.len()]),
                    Some(_) => None,
                };
                let boxed = task.map(|done| {
                    if done {
                        (Style::Green, "☑")
                    } else {
                        (Style::Dim, "☐")
                    }
                });
                for (style, m) in marker.map(|m| (look.bullet, m)).into_iter().chain(boxed) {
                    head.push((style, m.to_string()));
                    head.push((Style::Plain, " ".into()));
                }
                let hang = pad(head.iter().map(|(_, s)| s.width()).sum());
                out.extend(wrap_spans(&head, &spans(item.text), width, &hang));
            }
            Block::Note { n, text } => {
                let head = vec![(Style::Dim, format!("[{n}]")), (Style::Plain, " ".into())];
                let hang = pad(format!("[{n}] ").len());
                out.extend(wrap_spans(&head, &spans(text), width, &hang));
            }
            Block::Table(t) if look.plain_tables => out.extend(plain_table(&t, &notes, width)),
            Block::Table(t) => out.extend(table(&t, &notes, width)),
            Block::Text(l) => {
                let lead = l.len() - l.trim_start().len();
                let head = vec![(Style::Plain, l[..lead].to_string())];
                out.extend(wrap_spans(&head, &spans(&l[lead..]), width, &head));
            }
        }
    }
    out
}

/// A table in `width` columns: columns as wide as their widest cell, the
/// header bold over a rule, cells aligned as the delimiter row says. Too
/// wide, the widest columns narrow and wrap their cells at spaces, down to
/// their longest word; if even that does not fit, the table shows as typed.
fn table(t: &crate::markdown::Table, notes: &crate::markdown::Notes, width: usize) -> Vec<Line> {
    use crate::markdown::Align;
    let ncol = t.rows.iter().map(Vec::len).fold(t.align.len(), usize::max);
    let cells: Vec<Vec<Vec<(Style, String)>>> = t
        .rows
        .iter()
        .enumerate()
        .map(|(r, row)| {
            (0..ncol)
                .map(|c| {
                    let s = row
                        .get(c)
                        .map_or_else(Vec::new, |s| crate::markdown::spans_in(s, notes));
                    match r {
                        0 => s.into_iter().map(|(st, x)| (st.bold(), x)).collect(),
                        _ => s,
                    }
                })
                .collect()
        })
        .collect();
    let text = |s: &[(Style, String)]| s.iter().map(|(_, x)| x.as_str()).collect::<String>();
    let widest = |f: &dyn Fn(&str) -> usize| -> Vec<usize> {
        (0..ncol)
            .map(|c| cells.iter().map(|row| f(&text(&row[c]))).max().unwrap_or(0))
            .collect()
    };
    let natural = widest(&|s| s.width());
    let least = widest(&|s| s.split(' ').map(|w| w.width()).max().unwrap_or(0));
    let gaps = 3 * ncol.saturating_sub(1);
    if least.iter().sum::<usize>() + gaps > width {
        return t
            .lines
            .iter()
            .flat_map(|l| wrap_spans(&[], &[(Style::Plain, l.to_string())], width, &[]))
            .collect();
    }
    let mut cw = natural;
    while cw.iter().sum::<usize>() + gaps > width {
        let Some(c) = (0..ncol)
            .filter(|&c| cw[c] > least[c])
            .max_by_key(|&c| (cw[c], std::cmp::Reverse(c)))
        else {
            break;
        };
        cw[c] -= 1;
    }
    let wrapped: Vec<Vec<Vec<Line>>> = cells
        .iter()
        .map(|row| {
            row.iter()
                .zip(&cw)
                .map(|(s, &w)| wrap_spans(&[], s, w, &[]))
                .collect()
        })
        .collect();
    // A wrapped column is as wide as its widest line, not its share.
    for (c, w) in cw.iter_mut().enumerate() {
        *w = wrapped
            .iter()
            .flat_map(|row| &row[c])
            .map(Line::width)
            .max()
            .unwrap_or(0);
    }
    let mut out = Vec::new();
    for (r, wrapped) in wrapped.iter().enumerate() {
        let height = wrapped.iter().map(Vec::len).max().unwrap_or(1);
        for k in 0..height {
            let mut l = Line::new();
            for (c, cell) in wrapped.iter().enumerate() {
                if c > 0 {
                    l = l.push(Style::Faint, " │ ");
                }
                let part = cell.get(k).cloned().unwrap_or_default();
                let room = cw[c].saturating_sub(part.width());
                let before = match t.align.get(c) {
                    Some(Align::Right) => room,
                    Some(Align::Center) => room / 2,
                    _ => 0,
                };
                l = l.push(Style::Plain, " ".repeat(before));
                l.0.extend(part.0);
                l = l.push(Style::Plain, " ".repeat(room - before));
            }
            out.push(trim_end(l));
        }
        if r == 0 {
            let rule: Vec<String> = cw.iter().map(|&w| "─".repeat(w)).collect();
            out.push(Line::new().push(Style::Faint, rule.join("─┼─")));
        }
    }
    out
}

/// A table for the gutter view: columns three spaces apart without `│`,
/// the header bold over a rule, cells aligned as the delimiter row says. A
/// table wider than `width` shows each row as a record instead: its first
/// cell, then each other cell under its column's name, so it never falls
/// back to the raw pipes.
fn plain_table(
    t: &crate::markdown::Table,
    notes: &crate::markdown::Notes,
    width: usize,
) -> Vec<Line> {
    use crate::markdown::Align;
    let ncol = t.rows.iter().map(Vec::len).fold(t.align.len(), usize::max);
    let cell = |r: usize, c: usize| -> Vec<(Style, String)> {
        let s = t.rows[r]
            .get(c)
            .map_or_else(Vec::new, |s| crate::markdown::spans_in(s, notes));
        match r {
            0 => s.into_iter().map(|(st, x)| (st.bold(), x)).collect(),
            _ => s,
        }
    };
    let text = |s: &[(Style, String)]| s.iter().map(|(_, x)| x.as_str()).collect::<String>();
    let cw: Vec<usize> = (0..ncol)
        .map(|c| {
            (0..t.rows.len())
                .map(|r| text(&cell(r, c)).width())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let total = cw.iter().sum::<usize>() + 3 * ncol.saturating_sub(1);
    let mut out = Vec::new();
    if total <= width {
        for r in 0..t.rows.len() {
            let mut l = Line::new();
            for (c, &w) in cw.iter().enumerate() {
                if c > 0 {
                    l = l.push(Style::Plain, "   ");
                }
                let part = cell(r, c);
                let room = w.saturating_sub(text(&part).width());
                let before = match t.align.get(c) {
                    Some(Align::Right) => room,
                    Some(Align::Center) => room / 2,
                    _ => 0,
                };
                l = l.push(Style::Plain, " ".repeat(before));
                l.0.extend(part.into_iter().filter(|(_, x)| !x.is_empty()));
                l = l.push(Style::Plain, " ".repeat(room - before));
            }
            out.push(trim_end(l));
            if r == 0 {
                out.push(Line::new().push(Style::Faint, "─".repeat(total)));
            }
        }
        return out;
    }
    let names: Vec<String> = (0..ncol).map(|c| text(&cell(0, c))).collect();
    let name_w = names.iter().skip(1).map(|n| n.width()).max().unwrap_or(0);
    for r in 1..t.rows.len() {
        out.extend(wrap_spans(&[], &cell(r, 0), width, &[]));
        for (c, name) in names.iter().enumerate().skip(1) {
            let label = format!("  {name}{}  ", " ".repeat(name_w - name.width()));
            let hang = vec![(Style::Plain, " ".repeat(label.width()))];
            out.extend(wrap_spans(
                &[(Style::Faint, label)],
                &cell(r, c),
                width,
                &hang,
            ));
        }
    }
    out
}

/// The line without trailing blank space.
pub(crate) fn trim_end(mut l: Line) -> Line {
    while let Some((Style::Plain, s)) = l.0.last_mut() {
        let kept = s.trim_end().len();
        s.truncate(kept);
        if !s.is_empty() {
            break;
        }
        l.0.pop();
    }
    l
}

/// Consecutive characters of one style as one span.
fn to_line(chars: &[(char, Style)]) -> Line {
    let mut l = Line::new();
    for &(c, st) in chars {
        match l.0.last_mut() {
            Some((s, t)) if *s == st => t.push(c),
            _ => l.0.push((st, c.to_string())),
        }
    }
    l
}

/// `wrap` for one styled line: `body` breaks only at spaces, each kept
/// space in the style it had (a highlighted span stays one piece). `head`
/// starts the first row and `hang` each row after it; neither is ever
/// split from the text after it.
pub(crate) fn wrap_spans(
    head: &[(Style, String)],
    body: &[(Style, String)],
    width: usize,
    hang: &[(Style, String)],
) -> Vec<Line> {
    let chars = |spans: &[(Style, String)]| -> Vec<(char, Style)> {
        spans
            .iter()
            .flat_map(|(st, s)| s.chars().map(move |c| (c, *st)))
            .collect()
    };
    let cw = |c: &(char, Style)| c.0.width().unwrap_or(0);
    let (head, body, hang) = (chars(head), chars(body), chars(hang));
    let head_w: usize = head.iter().map(cw).sum();
    if head_w + body.iter().map(cw).sum::<usize>() <= width {
        return vec![to_line(&[head, body].concat())];
    }
    let hang_w: usize = hang.iter().map(cw).sum();
    // Words, and the style of the space before each word after the first.
    let mut words: Vec<&[(char, Style)]> = Vec::new();
    let mut seps: Vec<Style> = Vec::new();
    let mut start = 0;
    for (i, &(c, st)) in body.iter().enumerate() {
        if c == ' ' {
            words.push(&body[start..i]);
            seps.push(st);
            start = i + 1;
        }
    }
    words.push(&body[start..]);
    let mut rows = Vec::new();
    let mut row = head;
    let mut row_w = head_w;
    let mut empty = true;
    for (k, word) in words.iter().enumerate() {
        let w: usize = word.iter().map(cw).sum();
        if !empty && row_w + 1 + w > width {
            rows.push(std::mem::replace(&mut row, hang.clone()));
            row_w = hang_w;
            empty = true;
        }
        if !empty {
            row.push((' ', seps[k - 1]));
            row_w += 1;
        }
        row.extend_from_slice(word);
        row_w += w;
        empty = false;
    }
    rows.push(row);
    rows.iter().map(|r| to_line(r)).collect()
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
    let verdict_style = verdict_style(s.face);
    let last = (!s.verdict.is_empty()).then(|| parts.pop()).flatten();
    let mut l = Line::new()
        .push(Style::Accent, s.face.glyph())
        .push(Style::Dim, format!(" {}", parts.join(" · ")));
    if let Some(v) = last {
        l = l.push(Style::Dim, " · ").push(verdict_style, v);
    }
    l
}

pub(crate) fn verdict_style(face: Face) -> Style {
    match face {
        Face::Verified => Style::Green,
        Face::Unverified | Face::Stopped => Style::Yellow,
        _ => Style::Dim,
    }
}

/// The summary in `width` columns: one line if it fits, else the verdict on
/// a line of its own under the rest, so it never breaks mid-phrase.
pub fn summary_lines(s: &Summary, width: usize) -> Vec<Line> {
    let full = summary_line(s);
    if s.verdict.is_empty() || full.width() <= width {
        return vec![full];
    }
    let mut first = full;
    first.0.truncate(first.0.len() - 2);
    let indent = " ".repeat(s.face.glyph().width() + 1);
    let second = Line::new()
        .push(Style::Plain, indent)
        .push(verdict_style(s.face), s.verdict);
    vec![first, second]
}

/// What `Focus::end` hands back.
pub struct Finished {
    pub calls: usize,
    pub took: Duration,
    pub notes: Vec<String>,
    /// The gutter view printed the model's text as it streamed, so the
    /// answer is on screen already.
    pub shown: bool,
}

/// What the gutter view printed last, for the blank line between a
/// prompt, the model's text and a run of steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum After {
    Prompt,
    Text,
    Steps,
}

struct Inner {
    turn: Option<Turn>,
    /// The width of each row drawn, to move back over them.
    drawn: Vec<usize>,
    /// Steps of the turn printed below the last spill (its upper bound).
    spilled_to: usize,
    /// Whether pruned steps print at all (`--no-spill` turns it off).
    spill_on: bool,
    live: Live,
    paint: Option<Palette>,
    ui: Ui,
    /// The gutter view's text as it streams.
    composer: Composer,
    /// Lines settled since the last draw, printed above the live region.
    queue: Vec<Line>,
    /// Steps of the turn printed as rows.
    rowed: usize,
    after: After,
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
    /// Settled lines of `kind`, queued with a blank line before them when
    /// they follow something else.
    fn queue(&mut self, lines: Vec<Line>, kind: After) {
        if lines.is_empty() {
            return;
        }
        if self.after != kind {
            self.queue.push(Line::new());
        }
        self.after = kind;
        self.queue.extend(lines);
    }

    /// The gutter view, before the turn takes `e`: text settles as it
    /// streams, and all of it once something other than text follows.
    fn settle(&mut self, e: &Event) {
        let (width, _) = size();
        let lines = match e {
            Event::Text(t) => self.composer.push(t, width),
            Event::Calling(_)
            | Event::ToolStart { .. }
            | Event::ServerCall { .. }
            | Event::Note(_)
            | Event::Retry(_) => self.composer.finish(width),
            _ => Vec::new(),
        };
        self.queue(lines, After::Text);
        if let Event::Retry(why) = e {
            // What streamed before the break is printed already; the
            // request sent again streams it anew.
            let row = Line::new()
                .push(Style::Plain, "  ")
                .push(Style::Yellow, "!")
                .push(Style::Plain, "    ")
                .push(
                    Style::Dim,
                    format!(
                        "the stream broke ({}); sending the request again",
                        clean(why)
                    ),
                );
            self.queue(vec![row], After::Steps);
        }
    }

    /// The gutter view, after the turn took an event: each step that has
    /// finished, as a row, once. `end` also prints one cut short.
    fn rows(&mut self, now: Instant, end: bool) {
        let Some(turn) = &self.turn else {
            return;
        };
        let (width, _) = size();
        let width = width.saturating_sub(1).max(20);
        let mut rows = Vec::new();
        let mut i = self.rowed;
        while let Some(s) = turn.steps.get(i) {
            match s.mark {
                // Notes print after the turn; text was printed as text.
                Mark::Note | Mark::Said => {}
                Mark::Running if !end => break,
                Mark::Running => rows.push(
                    Line::new()
                        .push(Style::Plain, "  ")
                        .push(Style::Yellow, "!")
                        .push(Style::Plain, "    ")
                        .push(Style::Plain, s.text.clone())
                        .push(
                            Style::Faint,
                            format!(
                                "  cut short at {}",
                                duration(now.saturating_duration_since(s.started))
                            ),
                        )
                        .fit(width),
                ),
                Mark::Done | Mark::Failed => rows.push(gutter::step_row(s, now, width)),
            }
            i += 1;
        }
        self.rowed = i;
        self.queue(rows, After::Steps);
    }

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
        if self.ui == Ui::Gutter {
            return self.redraw_gutter();
        }
        let Some(turn) = &self.turn else {
            return;
        };
        let (width, height) = size();
        let (lines, first) = frame(
            turn,
            &self.live.text(),
            Instant::now(),
            width,
            box_rows(height),
        );
        // Steps the box pruned print once, so scrollback keeps the turn's
        // whole path; skipping it (`--no-spill`, the ablation) leaves the
        // box as it was. The rows go between the blanked frame and the new
        // one, in the same synchronized write: the erase puts the cursor at
        // the old frame's top, the spill fills from there, and the frame
        // draws below the spill. As the frame regrows it pushes the spilled
        // rows up into scrollback; the frame's own erase never reaches them.
        let spill: Vec<String> = if self.spill_on && first > self.spilled_to {
            let to = first.max(self.spilled_to);
            let rows = spill_rows(
                turn,
                self.spilled_to,
                to,
                width.saturating_sub(1),
                Instant::now(),
            );
            self.spilled_to = to;
            rows.iter().map(|l| l.render(self.paint)).collect()
        } else {
            Vec::new()
        };
        // One write, inside synchronized output where the terminal has it.
        let mut s = String::from("\x1b[?2026h");
        self.erase(&mut s, width);
        for l in &spill {
            s.push_str(l);
            s.push_str("\r\n");
        }
        for l in &lines {
            s.push_str(&l.render(self.paint));
            s.push_str("\r\n");
            self.drawn.push(l.width());
        }
        s.push_str("\x1b[?2026l");
        let mut out = io::stdout().lock();
        let _ = out.write_all(s.as_bytes());
        let _ = out.flush();
    }

    /// The gutter view's draw: what settled prints once, above the live
    /// region, in the same synchronized write that draws the region again.
    fn redraw_gutter(&mut self) {
        let Some(turn) = &self.turn else {
            return;
        };
        let (width, height) = size();
        let now = Instant::now();
        let pending = self.composer.pending(width);
        let lines = gutter::live(
            turn,
            &pending,
            &self.live.text(),
            now,
            width,
            box_rows(height),
        );
        let settled: Vec<String> = self.queue.drain(..).map(|l| l.render(self.paint)).collect();
        let mut s = String::from("\x1b[?2026h");
        self.erase(&mut s, width);
        for l in &settled {
            s.push_str(l);
            s.push_str("\r\n");
        }
        for l in &lines {
            s.push_str(&l.render(self.paint));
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
    /// A focus drawing view `ui`. The classic view prints the steps its
    /// box prunes unless `spill` is off (`--no-spill`).
    pub fn new(live: Live, paint: Option<Palette>, spill: bool, ui: Ui) -> Self {
        let f = Focus(Arc::new(Mutex::new(Inner {
            turn: None,
            drawn: Vec::new(),
            spilled_to: 0,
            spill_on: spill,
            live,
            paint,
            ui,
            composer: Composer::new(paint.is_some()),
            queue: Vec::new(),
            rowed: 0,
            after: After::Prompt,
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

    pub fn paint(&self) -> Option<Palette> {
        self.0.lock().ok().and_then(|i| i.paint)
    }

    /// Draws in `paint` from the next frame (`/theme`).
    pub fn set_paint(&self, paint: Option<Palette>) {
        if let Ok(mut i) = self.0.lock() {
            i.paint = paint;
        }
    }

    pub fn begin(&self) {
        if let Ok(mut i) = self.0.lock() {
            i.turn = Some(Turn::new(Instant::now()));
            i.drawn.clear();
            i.spilled_to = 0;
            i.composer = Composer::new(i.paint.is_some());
            i.queue.clear();
            i.rowed = 0;
            i.after = After::Prompt;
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
                shown: false,
            };
        };
        let (width, _) = size();
        let mut s = String::new();
        i.erase(&mut s, width);
        if i.ui == Ui::Gutter {
            let lines = i.composer.finish(width);
            i.queue(lines, After::Text);
            i.rows(Instant::now(), true);
            let settled = std::mem::take(&mut i.queue);
            for l in settled {
                s.push_str(&l.render(i.paint));
                s.push_str("\r\n");
            }
        }
        s.push_str("\x1b[?25h");
        let mut out = io::stdout().lock();
        let _ = out.write_all(s.as_bytes());
        let _ = out.flush();
        let shown = i.ui == Ui::Gutter && i.composer.shown();
        let turn = i.turn.take();
        match turn {
            Some(t) => Finished {
                calls: t.calls(),
                took: t.elapsed(Instant::now()),
                notes: t.notes,
                shown,
            },
            None => Finished {
                calls: 0,
                took: Duration::ZERO,
                notes: Vec::new(),
                shown,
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
        if i.turn.is_none() {
            // Outside a turn (none today) a line is printed as it is.
            if let Event::Note(n) = e {
                println!("{n}");
            }
            return;
        }
        let gutter = i.ui == Ui::Gutter;
        if gutter {
            i.settle(&e);
        }
        let now = Instant::now();
        if let Some(t) = i.turn.as_mut() {
            t.apply(e, now);
        }
        if gutter {
            i.rows(now, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{Depth, INK};

    const P: Palette = Palette {
        theme: &INK,
        depth: Depth::Ansi256,
    };

    fn text(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|l| l.render(None)).collect()
    }

    #[test]
    fn lines_fit_their_width_and_drop_escapes() {
        let l = Line::new()
            .push(Style::Plain, "abcdef")
            .push(Style::Dim, "ghij");
        assert_eq!(l.clone().fit(10).render(None), "abcdefghij");
        assert_eq!(l.clone().fit(5).render(None), "abcd…");
        assert_eq!(l.fit(5).width(), 5);
        assert_eq!(clean("\x1b[32mok\x1b[0m\tdone"), "ok    done");
        assert_eq!(clean("[10%]\r[50%]\r[100%]"), "[100%]");
        assert_eq!(tail_fit("abcdefgh", 4), "…fgh");
        assert_eq!(
            Line::new().push(Style::Green, "+4").render(Some(P)),
            format!("\x1b[{}m+4\x1b[0m", P.fg(INK.ok))
        );
        // Plain text keeps the terminal's own colors in any theme.
        assert_eq!(Line::new().push(Style::Plain, "x").render(Some(P)), "x");
        assert_eq!(
            Line::new().push(Style::Code, "x").render(Some(P)),
            "\x1b[38;5;231;48;5;235mx\x1b[0m"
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
        let (fl, first) = frame(
            &t,
            "tests/test_orders.py ....\n\ncollecting 36 of 38\n",
            t0 + Duration::from_millis(3000),
            60,
            20,
        );
        let f = text(&fl);
        assert_eq!(first, 0);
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
    fn the_box_grows_with_the_terminal_and_still_fits_a_short_one() {
        assert_eq!(box_rows(10), 8);
        assert_eq!(box_rows(24), 16);
        assert_eq!(box_rows(60), 40);
        assert_eq!(box_rows(200), 60);
        let t0 = Instant::now();
        let t = turn_at(t0);
        let out: String = (0..40).map(|i| format!("line {i}\n")).collect();
        let now = t0 + Duration::from_millis(3000);
        let (fl_s, first_s) = frame(&t, &out, now, 60, box_rows(24));
        let (fl_t, first_t) = frame(&t, &out, now, 60, box_rows(60));
        let short = text(&fl_s);
        let tall = text(&fl_t);
        assert_eq!((first_s, first_t), (0, 0));
        let tail = |f: &[String]| f.iter().filter(|l| l.contains("line ")).count();
        assert_eq!((tail(&short), tail(&tall)), (4, 10));
        assert!(short.len() <= 22 && tall.len() <= 58);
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
        let (fl, first) = frame(&t, "", t0, 50, 10);
        let f = text(&fl);
        assert_eq!(first, 25, "the window names its first step");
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
    fn steps_the_box_prunes_spill_once_in_order() {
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
            if i == 4 {
                t.apply(Event::Note("dizzi gate: no check ran".into()), t0);
            }
        }
        // The first 25 leave the box: 24 tool steps (one index is the
        // note, which is not spilled; it prints after the turn anyway).
        let rows = spill_rows(&t, 0, 25, 50, t0);
        assert_eq!(rows.len(), 24, "one step in the range is a note");
        let f = text(&rows);
        assert!(f[0].contains("✓ read_file f0.rs"), "{}", f[0]);
        assert!(f[1].contains("✗ read_file f1.rs"), "{}", f[1]);
        assert!(f.last().unwrap().contains("f23"), "{}", f.last().unwrap());
        assert!(rows.iter().all(|l| l.width() <= 50), "{:?}", f);
        assert!(!f.iter().any(|l| l.contains("dizzi gate")));
        // The next three spill the same way, and a range nothing left in is
        // nothing to print.
        let more = spill_rows(&t, 25, 28, 50, t0);
        assert_eq!(more.len(), 3);
        // Step index 25 is f24 (the note took one slot).
        assert!(text(&more)[0].contains("f24"), "{}", text(&more)[0]);
        assert_eq!(
            spill_rows(&t, 25, 25, 50, t0),
            Vec::<Line>::new(),
            "nothing between equal bounds"
        );
    }

    #[test]
    fn a_still_running_step_spills_as_cut_short() {
        let t0 = Instant::now();
        let mut t = Turn::new(t0);
        t.apply(
            Event::ToolStart {
                name: "bash".into(),
                label: "sleep 30".into(),
            },
            t0,
        );
        let rows = spill_rows(&t, 0, 1, 50, t0 + Duration::from_millis(1500));
        let f = text(&rows);
        assert_eq!(f.len(), 1);
        assert!(f[0].contains("! bash sleep 30"), "{}", f[0]);
        assert!(f[0].contains("1.5s"), "{}", f[0]);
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
        let tilde = "~~~\nlet a_very_long_line_of_code = call(argument_one, argument_two);\n~~~";
        assert_eq!(wrap(tilde, 20), tilde);
        assert_eq!(
            wrap("averyveryverylongwordthatcannotbreak ok", 20),
            "averyveryverylongwordthatcannotbreak\nok"
        );
    }

    #[test]
    fn a_color_answer_renders_markdown_and_wraps_by_what_shows() {
        let text = |l: &Line| l.0.iter().map(|(_, s)| s.as_str()).collect::<String>();
        let texts = |ls: &[Line]| ls.iter().map(text).collect::<Vec<_>>();
        // The markers take no room: 20 columns of visible text fit in 20.
        let one = answer("**bold** and `code` x", 20);
        assert_eq!(one.len(), 1);
        assert_eq!(text(&one[0]), "bold and code x");
        // A bold phrase across the wrap stays bold on both lines.
        let w = answer("start **a bold phrase that wraps** end", 20);
        assert_eq!(
            w.iter().map(text).collect::<Vec<_>>(),
            ["start a bold phrase", "that wraps end"]
        );
        assert_eq!(w[1].0[0], (Style::Bold, "that wraps".into()));
        // A highlighted span keeps its spaces in its own style; one wider
        // than the line breaks at a space like any text.
        let c = answer("run `cargo test --workspace` now", 20);
        assert_eq!(
            c[0].0,
            [
                (Style::Plain, "run ".into()),
                (Style::Code, "cargo test".into())
            ]
        );
        assert_eq!(c[1].0[0], (Style::Code, "--workspace".into()));
        // A list item keeps its indent; a long URL is never split.
        let url = "https://example.com/a/very/long/path/that/does/not/fit";
        let l = answer(&format!("- see {url} for it"), 20);
        assert_eq!(text(&l[1]), format!("  {url}"));
        assert_eq!(l[1].0[1], (Style::Link, url.to_string()));
        // Code blocks are left as written, markers and all.
        let fenced = answer("```\nlet x = **y**; // `z`\n```", 20);
        assert_eq!(text(&fenced[1]), "let x = **y**; // `z`");
        assert_eq!(fenced[0].0[0].0, Style::Faint);
        let tilde = answer("~~~ rust\nlet x = ~~y~~;\n~~~", 20);
        assert_eq!(texts(&tilde), ["~~~ rust", "let x = ~~y~~;", "~~~"]);
        assert_eq!(tilde[2].0[0].0, Style::Faint);
        // A setext title renders as a heading, its underline gone.
        let title = answer("Title\n=====\nbody", 20);
        assert_eq!(texts(&title), ["Title", "body"]);
        assert_eq!(title[0].0[0].0, Style::Heading);
    }

    #[test]
    fn a_color_answer_renders_lists_like_a_preview() {
        let text = |l: &Line| l.0.iter().map(|(_, s)| s.as_str()).collect::<String>();
        let texts = |ls: &[Line]| ls.iter().map(text).collect::<Vec<_>>();
        // Bullets become a glyph per depth, dimmed; the text keeps its markdown.
        let b = answer(
            "- one **two**\n* three\n  + nested\n    - deeper\n+ back",
            40,
        );
        assert_eq!(
            texts(&b),
            [
                "• one two",
                "• three",
                "  ◦ nested",
                "    ▪ deeper",
                "• back"
            ]
        );
        assert_eq!(b[0].0[0], (Style::Dim, "•".into()));
        assert_eq!(b[0].0[2], (Style::Bold, "two".into()));
        // Numbers keep their value, dimmed, right-aligned within their list,
        // across blank lines and indented continuation text.
        let n = answer("9. nine\n\n   more of nine\n10. ten\n11) eleven", 40);
        assert_eq!(
            texts(&n),
            [" 9. nine", "", "   more of nine", "10. ten", "11) eleven"]
        );
        assert_eq!(n[0].0[1], (Style::Dim, "9.".into()));
        // Unindented text ends a list: the next one aligns on its own.
        let two = answer("1. a\n10. b\ntext\n1. c", 40);
        assert_eq!(texts(&two), [" 1. a", "10. b", "text", "1. c"]);
        // A nested list sits under its parent's text, its own depth.
        let mixed = answer("1. step\n   - detail\n2. next", 40);
        assert_eq!(texts(&mixed), ["1. step", "   ◦ detail", "2. next"]);
        // A wrapped item continues under its text, past the padding too.
        let w = answer("9. x\n10. a long item that wraps around", 20);
        assert_eq!(
            texts(&w),
            [" 9. x", "10. a long item that", "    wraps around"]
        );
        let wb = answer("- a bullet item that wraps here", 20);
        assert_eq!(texts(&wb), ["• a bullet item that", "  wraps here"]);
        // Not lists: emphasis, rules, numbers without a space, fenced code.
        assert_eq!(
            texts(&answer(
                "**bold** start\n* * *\n3.14 is pi\n1.5x faster",
                20
            )),
            ["bold start", &"─".repeat(20), "3.14 is pi", "1.5x faster"]
        );
        let code = answer("```\n- raw\n1. raw\n```", 40);
        assert_eq!(text(&code[1]), "- raw");
        assert_eq!(text(&code[2]), "1. raw");
    }

    #[test]
    fn a_color_answer_renders_blocks_like_a_preview() {
        let text = |l: &Line| l.0.iter().map(|(_, s)| s.as_str()).collect::<String>();
        let texts = |ls: &[Line]| ls.iter().map(text).collect::<Vec<_>>();
        // Headings lose their markers: levels 1 and 2 colored, deeper bold,
        // code in them still highlighted.
        let h = answer("# Top\n## Run `x`\n### Deeper", 40);
        assert_eq!(texts(&h), ["Top", "Run x", "Deeper"]);
        assert_eq!(h[0].0, [(Style::Heading, "Top".into())]);
        assert_eq!(h[1].0[1], (Style::Code, "x".into()));
        assert_eq!(h[2].0, [(Style::Bold, "Deeper".into())]);
        // A quote keeps its bars on every wrapped line, its text dimmed.
        let q = answer("> > a quoted line that wraps", 20);
        assert_eq!(texts(&q), ["│ │ a quoted line", "│ │ that wraps"]);
        assert_eq!(q[1].0[1], (Style::Dim, "that wraps".into()));
        // A task shows its box instead of a bullet; a numbered one keeps
        // its number.
        let t = answer("- [x] done\n- [ ] open item that wraps\n1. [ ] first", 20);
        assert_eq!(
            texts(&t),
            ["☑ done", "☐ open item that", "  wraps", "1. ☐ first"]
        );
        assert_eq!(t[0].0[0], (Style::Green, "☑".into()));
        // Footnotes are numbered by where they first show, defined or not
        // referenced yet; an undefined one stays as typed.
        let f = answer("b[^z] then a[^a] and [^none]\n\n[^a]: first\n[^z]: zed", 40);
        assert_eq!(
            texts(&f),
            ["b[1] then a[2] and [^none]", "", "[2] first", "[1] zed"]
        );
        assert_eq!(f[0].0[1], (Style::Dim, "[1]".into()));
    }

    #[test]
    fn a_color_answer_draws_tables_as_aligned_columns() {
        let text = |l: &Line| l.0.iter().map(|(_, s)| s.as_str()).collect::<String>();
        let texts = |ls: &[Line]| ls.iter().map(text).collect::<Vec<_>>();
        let src = "| Name | Mid | N |\n|:--|:-:|--:|\n| **a** | x | 1 |\n| bb | yyy | 100 |";
        let t = answer(src, 40);
        assert_eq!(
            texts(&t),
            [
                "Name │ Mid │   N",
                "─────┼─────┼────",
                "a    │  x  │   1",
                "bb   │ yyy │ 100"
            ]
        );
        assert_eq!(t[0].0[0], (Style::Bold, "Name".into()));
        assert_eq!(t[2].0[0], (Style::Bold, "a".into()));
        // Too wide: the widest column wraps at spaces, the others hold.
        let wide = "| k | v |\n|---|---|\n| key | a long value that will not fit |";
        assert_eq!(
            texts(&answer(wide, 20)),
            [
                "k   │ v",
                "────┼──────────────",
                "key │ a long value",
                "    │ that will not",
                "    │ fit"
            ]
        );
        // Narrower than its longest words: shown as typed, wrapped like text.
        let words = "| a | b |\n|---|---|\n| averyveryverylongword | anotherverylongword |";
        let raw = answer(words, 20);
        assert_eq!(
            texts(&raw).join(" ").split_whitespace().collect::<Vec<_>>(),
            words.split_whitespace().collect::<Vec<_>>()
        );
        assert!(raw
            .iter()
            .flat_map(|l| &l.0)
            .all(|(st, _)| *st == Style::Plain));
        assert!(answer(src, 40).iter().all(|l| l.width() <= 40));
    }

    #[test]
    fn emphasis_renders_with_its_own_escapes() {
        let e = |b, i, s| {
            Style::text(Em {
                bold: b,
                italic: i,
                strike: s,
            })
        };
        assert_eq!(e(false, false, false), Style::Plain);
        assert_eq!(e(true, false, false), Style::Bold);
        assert_eq!(e(true, true, false).sgr(&P), "\x1b[1;3m");
        assert_eq!(e(true, false, true).sgr(&P), "\x1b[1;9m");
        assert_eq!(e(false, false, true).sgr(&P), "\x1b[9m");
        assert_eq!(
            Style::Em(Em {
                bold: false,
                italic: true,
                strike: false
            })
            .bold(),
            e(true, true, false)
        );
    }

    #[test]
    fn a_link_renders_as_a_hyperlink_to_its_own_text_and_a_cut_one_is_plain() {
        let url = "https://example.com/x";
        let l = Line::new()
            .push(Style::Plain, "see ")
            .push(Style::Link, url);
        assert_eq!(
            l.render(Some(P)),
            format!("see \x1b]8;;{url}\x1b\\\x1b[4m{url}\x1b[0m\x1b]8;;\x1b\\")
        );
        assert_eq!(l.render(None), format!("see {url}"));
        let cut = l.fit(10);
        assert!(cut.0.iter().all(|(st, _)| *st != Style::Link), "{cut:?}");
    }

    #[test]
    fn notes_stay_for_the_summary_and_a_turn_is_one_line_after() {
        let t0 = Instant::now();
        let mut t = Turn::new(t0);
        t.apply(Event::Text("Done.".into()), t0);
        t.apply(Event::Note("dizzi gate: no check ran".into()), t0);
        assert_eq!(t.notes, ["dizzi gate: no check ran"]);
        let (fl, first) = frame(&t, "", t0, 60, 20);
        let f = text(&fl);
        assert_eq!(first, 0);
        assert!(f[1].contains("» Done."), "{}", f[1]);
        assert!(f[2].contains("! dizzi gate: no check ran"), "{}", f[2]);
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
            s.render(None),
            "[^_^] 6 steps · 19s · ~$0.06 · ctx 46.0k · session ~$0.21 · verified"
        );
    }

    #[test]
    fn a_summary_too_wide_puts_its_verdict_on_its_own_line() {
        let s = Summary {
            face: Face::Unverified,
            calls: 5,
            took: Duration::from_secs(103),
            cost: "~$0.00",
            context: "1.9k",
            session: "~$0.00",
            verdict: "unverified: code changed after the last passing check",
        };
        assert_eq!(summary_lines(&s, 200), vec![summary_line(&s)]);
        let two = summary_lines(&s, 100);
        assert_eq!(two.len(), 2);
        assert!(two.iter().all(|l| l.width() <= 100), "{two:?}");
        assert!(!two[0].render(None).contains("unverified"));
        assert_eq!(two[1].render(None), format!("      {}", s.verdict));
        assert_eq!(two[1].0[1].0, Style::Yellow);
    }
}
