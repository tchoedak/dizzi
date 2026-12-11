//! The gutter view (`--ui gutter`, the default at a terminal): the REPL's
//! conversation as scrollback keeps it, every line with a role. A left
//! gutter `GUTTER` columns wide says who is speaking: a prompt the human
//! sent is a tinted "you" band, the model's text and each step dizzi ran sit
//! past the gutter, and a turn ends in one receipt line that starts with the
//! mascot's face and says whether the work was verified.
//!
//! Everything a turn prints is printed once, in order, and never redrawn:
//! finished steps as rows, the model's text as it settles (`Composer`). Only
//! the live region below it (`live`: unsettled text, the running step and a
//! status rule) is redrawn. Code blocks start at column 0 on a band painted
//! to the terminal's edge, so they copy without leading or trailing spaces;
//! nothing in scrollback is right-aligned or padded to the width, so a
//! narrower terminal does not break those lines in two.
//!
//! Pure; `focus.rs` owns the terminal.

use std::time::{Duration, Instant};

use unicode_width::UnicodeWidthStr;

use crate::focus::{
    clean, detail, duration, live_lines, spinner, tail_fit, verdict_style, Band, Doing, Line, Look,
    Mark, Step, Style, Turn,
};
use crate::markdown::{fences, Fenced};
use crate::mascot::Face;

/// Which view a terminal session draws: this one, or the classic live box
/// (the ablation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ui {
    Gutter,
    Classic,
}

/// The view `--ui` names, else `DIZZI_UI`, else the gutter view. An unknown
/// name is an error that lists the views.
pub fn ui(flag: Option<&str>, env: Option<&str>) -> Result<Ui, String> {
    let name = match (flag, env.map(str::trim).filter(|e| !e.is_empty())) {
        (Some(f), _) => f,
        (None, Some(e)) => e,
        (None, None) => return Ok(Ui::Gutter),
    };
    match name.trim().to_ascii_lowercase().as_str() {
        "gutter" => Ok(Ui::Gutter),
        "classic" => Ok(Ui::Classic),
        other => Err(format!("no view {other:?}; the views are gutter, classic")),
    }
}

/// Columns of the left gutter.
pub const GUTTER: usize = 7;

/// Columns a step's target is padded to, so the results of short ones line
/// up.
const TARGET: usize = 24;

/// Source lines a paragraph is held before it settles without its blank
/// line, so a long one never outgrows the live region.
const HELD: usize = 40;

/// How the gutter view draws an answer's blocks.
pub const LOOK: Look = Look {
    plain_tables: true,
    heading_rule: true,
    bullet: Style::Accent,
};

fn indent() -> Line {
    Line::new().push(Style::Plain, " ".repeat(GUTTER))
}

/// A prompt the human sent, as scrollback keeps it: `▌ you` in the gutter,
/// the text wrapped past it, every row on the "you" band.
pub fn you(text: &str, width: usize) -> Vec<Line> {
    let body = crate::focus::wrap(text.trim_end(), width.saturating_sub(GUTTER));
    let rows: Vec<&str> = body.lines().collect();
    if rows.is_empty() {
        return vec![Line::new()
            .push(Style::Accent, "▌")
            .push(Style::Accent, " you")
            .band(Band::You)];
    }
    rows.iter()
        .enumerate()
        .map(|(i, row)| {
            let head = Line::new().push(Style::Accent, "▌");
            let head = if i == 0 {
                head.push(Style::Accent, " you  ")
            } else {
                head.push(Style::Plain, "      ")
            };
            head.push(Style::Plain, clean(row)).band(Band::You)
        })
        .collect()
}

/// The banner: `first` (the face, then what the session runs on) and the
/// faint `second` (where it is kept, what differs from the defaults), each
/// wrapped at spaces to `width` less one column, rows after a line's first
/// past the gutter.
pub fn banner(first: &[(Style, String)], second: &str, width: usize) -> Vec<Line> {
    let w = width.saturating_sub(1).max(GUTTER + 20);
    let hang = vec![(Style::Plain, " ".repeat(GUTTER))];
    let (head, body) = first.split_at(first.len().min(1));
    let mut out = crate::focus::wrap_spans(head, body, w, &hang);
    out.extend(crate::focus::wrap_spans(
        &hang,
        &[(Style::Faint, second.to_string())],
        w,
        &hang,
    ));
    out
}

/// A tool's name as a step row shows it.
fn short(name: &str) -> &str {
    match name {
        "read_file" => "read",
        "edit_file" => "edit",
        "write_file" => "write",
        n => n,
    }
}

/// A step as a row: its mark in the gutter, the tool's short name, what it
/// ran on, and what came of it, with how long it took when that was half a
/// second or more. A running step shows the spinner and its time so far.
pub(crate) fn step_row(s: &Step, now: Instant, width: usize) -> Line {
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
    let mut l = Line::new()
        .push(Style::Plain, "  ")
        .push(style, mark)
        .push(Style::Plain, "    ");
    if matches!(s.mark, Mark::Said | Mark::Note) {
        return l.push(Style::Dim, s.text.clone()).fit(width);
    }
    let (name, target) = s.text.split_once(' ').unwrap_or((s.text.as_str(), ""));
    l = l.push(Style::Dim, format!("{:<5} ", short(name))).push(
        if s.mark == Mark::Running {
            Style::Bold
        } else {
            Style::Plain
        },
        target,
    );
    let time = match (s.mark, s.took) {
        (Mark::Running, _) => duration(now.saturating_duration_since(s.started)),
        (_, Some(t)) if t >= Duration::from_millis(500) => duration(t),
        _ => String::new(),
    };
    if !s.detail.is_empty() || !time.is_empty() {
        l = l.push(
            Style::Plain,
            " ".repeat(TARGET.saturating_sub(target.width()) + 2),
        );
    }
    if !s.detail.is_empty() {
        if s.mark == Mark::Failed {
            l = l.push(Style::Red, s.detail.clone());
        } else {
            l.0.extend(detail(&s.detail).0);
        }
    }
    if !time.is_empty() {
        if !s.detail.is_empty() {
            l = l.push(Style::Plain, "  ");
        }
        l = l.push(Style::Faint, time);
    }
    l.fit(width)
}

/// What a finished turn's last line says.
pub struct Receipt<'a> {
    pub face: Face,
    pub calls: usize,
    pub took: Duration,
    /// The turn's cost, e.g. `~$0.03`.
    pub cost: &'a str,
    /// The face in words (`run::verdict`); empty says nothing.
    pub verdict: &'a str,
    /// Why, after the verdict: `python3 -m unittest passed after the last edit`.
    pub reason: &'a str,
}

fn steps(n: usize) -> String {
    match n {
        1 => "1 step".to_string(),
        n => format!("{n} steps"),
    }
}

/// The receipt in `width` columns: the face in the gutter, then the steps,
/// time, cost and verdict. When it does not fit, the verdict and its reason
/// go on a line of their own past the gutter.
pub fn receipt(r: &Receipt, width: usize) -> Vec<Line> {
    let face = r.face.glyph();
    let head = Line::new()
        .push(Style::Accent, face)
        .push(
            Style::Plain,
            " ".repeat(GUTTER.saturating_sub(face.width())),
        )
        .push(
            Style::Dim,
            format!("{} · {} · {}", steps(r.calls), duration(r.took), r.cost),
        );
    if r.verdict.is_empty() {
        return vec![head];
    }
    let mut tail = Line::new().push(verdict_style(r.face), r.verdict);
    if !r.reason.is_empty() {
        tail = tail.push(Style::Faint, format!(" · {}", r.reason));
    }
    if head.width() + 3 + tail.width() <= width {
        let mut l = head.push(Style::Dim, " · ");
        l.0.extend(tail.0);
        return vec![l];
    }
    let mut second = indent();
    second.0.extend(tail.0);
    vec![head, second]
}

/// Model text that holds no code fence, past the gutter, wrapped to fit
/// `width` columns.
pub fn prose(text: &str, width: usize) -> Vec<Line> {
    crate::focus::answer_with(text, width.saturating_sub(GUTTER), &LOOK)
        .into_iter()
        .map(|l| {
            if l.0.is_empty() {
                return l;
            }
            let mut p = indent();
            p.0.extend(l.0);
            p
        })
        .collect()
}

/// What the composer settled last, for the blank lines between blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Last {
    Nothing,
    Text,
    Code,
}

/// The model's text as it streams. Text settles, and is printed once, at
/// block boundaries: a paragraph, list or table at the blank line after it,
/// a code block line by line. What has not settled shows in the live region
/// (`pending`) until it does. A blank line is kept only when something
/// follows it, and prose and code always have one between them.
pub struct Composer {
    color: bool,
    /// The text block's complete lines.
    lines: Vec<String>,
    /// The line still streaming.
    partial: String,
    /// Lines looked at.
    done: usize,
    /// The first line of the prose not yet settled.
    prose_from: usize,
    /// Inside a code block: its language.
    lang: Option<String>,
    last: Last,
    /// A blank line waits for what follows it.
    gap: bool,
    shown: bool,
}

impl Composer {
    /// A composer for a color terminal (code on bands) or not (code as
    /// typed, fences and all).
    pub fn new(color: bool) -> Self {
        Composer {
            color,
            lines: Vec::new(),
            partial: String::new(),
            done: 0,
            prose_from: 0,
            lang: None,
            last: Last::Nothing,
            gap: false,
            shown: false,
        }
    }

    /// Takes a piece of streamed text; returns the lines it settled.
    pub fn push(&mut self, text: &str, width: usize) -> Vec<Line> {
        if !text.is_empty() {
            self.shown = true;
        }
        self.partial.push_str(text);
        while let Some(i) = self.partial.find('\n') {
            let line = self.partial[..i].trim_end_matches('\r').to_string();
            self.partial.drain(..=i);
            self.lines.push(line);
        }
        self.settle(width)
    }

    /// What has not settled, as the live region shows it.
    pub fn pending(&self, width: usize) -> Vec<Line> {
        let (lines, kind) = if self.lang.is_some() {
            if self.partial.is_empty() {
                return Vec::new();
            }
            (vec![self.code(&self.partial)], Last::Code)
        } else {
            let mut text = self.lines[self.prose_from..].join("\n");
            if !self.partial.is_empty() {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&self.partial);
            }
            if text.trim().is_empty() {
                return Vec::new();
            }
            (prose(&text, width), Last::Text)
        };
        let mut out = Vec::new();
        if self.blank_before(kind) {
            out.push(Line::new());
        }
        out.extend(lines);
        out
    }

    /// Settles everything: the text block ended (a call follows it, or the
    /// turn ended). The next text starts outside any code block.
    pub fn finish(&mut self, width: usize) -> Vec<Line> {
        if !self.partial.is_empty() {
            let rest = std::mem::take(&mut self.partial);
            self.lines.push(rest.trim_end_matches('\r').to_string());
        }
        let mut out = self.settle(width);
        if let Some(lang) = self.lang.take() {
            // A code block the model never closed still gets its last row.
            let close = if self.color {
                Line::new().band(Band::Code)
            } else {
                Line::new().push(Style::Faint, format!("``` {lang}").trim_end().to_string())
            };
            self.emit(&mut out, vec![close], Last::Code);
        } else {
            let held = self.flush(self.lines.len(), width);
            self.emit(&mut out, held, Last::Text);
        }
        self.lines.clear();
        self.done = 0;
        self.prose_from = 0;
        self.last = Last::Nothing;
        self.gap = false;
        out
    }

    /// Whether any text has been taken since the composer was made.
    pub fn shown(&self) -> bool {
        self.shown
    }

    /// Looks at the lines not yet looked at; returns what settled.
    fn settle(&mut self, width: usize) -> Vec<Line> {
        let fenced = {
            let refs: Vec<&str> = self.lines.iter().map(String::as_str).collect();
            fences(&refs)
        };
        let mut out = Vec::new();
        for (i, f) in fenced.iter().enumerate().skip(self.done) {
            let line = self.lines[i].clone();
            match f {
                Fenced::Open => {
                    let held = self.flush(i, width);
                    self.emit(&mut out, held, Last::Text);
                    self.lang = Some(info(&line));
                    let label = if self.color {
                        let lang = self.lang.as_deref().unwrap_or_default();
                        Line::new()
                            .push(Style::Dim, if lang.is_empty() { "code" } else { lang })
                            .band(Band::Code)
                    } else {
                        Line::new().push(Style::Faint, line)
                    };
                    self.emit(&mut out, vec![label], Last::Code);
                    self.prose_from = i + 1;
                }
                Fenced::Inside => {
                    let l = self.code(&line);
                    self.emit(&mut out, vec![l], Last::Code);
                    self.prose_from = i + 1;
                }
                Fenced::Close => {
                    let l = if self.color {
                        Line::new().band(Band::Code)
                    } else {
                        Line::new().push(Style::Faint, line)
                    };
                    self.emit(&mut out, vec![l], Last::Code);
                    self.lang = None;
                    self.prose_from = i + 1;
                }
                Fenced::No if line.trim().is_empty() => {
                    let held = self.flush(i, width);
                    self.emit(&mut out, held, Last::Text);
                    self.gap = true;
                    self.prose_from = i + 1;
                }
                Fenced::No => {
                    if i + 1 - self.prose_from >= HELD {
                        let held = self.flush(i + 1, width);
                        self.emit(&mut out, held, Last::Text);
                        self.prose_from = i + 1;
                    }
                }
            }
        }
        self.done = self.lines.len();
        out
    }

    /// The prose from `prose_from` up to line `to`, drawn.
    fn flush(&self, to: usize, width: usize) -> Vec<Line> {
        let text = self.lines[self.prose_from.min(to)..to].join("\n");
        if text.trim().is_empty() {
            return Vec::new();
        }
        prose(&text, width)
    }

    /// Whether a blank line goes before settled lines of `kind`.
    fn blank_before(&self, kind: Last) -> bool {
        let switch = matches!(
            (self.last, kind),
            (Last::Text, Last::Code) | (Last::Code, Last::Text)
        );
        self.last != Last::Nothing && (self.gap || switch)
    }

    fn emit(&mut self, out: &mut Vec<Line>, lines: Vec<Line>, kind: Last) {
        if lines.is_empty() {
            return;
        }
        if self.blank_before(kind) {
            out.push(Line::new());
        }
        self.gap = false;
        self.last = kind;
        out.extend(lines);
    }

    /// A line of a code block: from column 0, on the code band, a diff's
    /// added and removed lines on their own bands; without color, as typed.
    fn code(&self, line: &str) -> Line {
        let line = clean(line);
        if !self.color {
            return Line::new().push(Style::Plain, line);
        }
        let diff = matches!(self.lang.as_deref(), Some("diff" | "patch"));
        match line.chars().next() {
            Some('+') if diff => Line::new().push(Style::Green, line).band(Band::Add),
            Some('-') if diff => Line::new().push(Style::Red, line).band(Band::Del),
            _ => Line::new().push(Style::Plain, line).band(Band::Code),
        }
    }
}

/// A code fence's language: the first word of its info string, lowercased.
fn info(fence: &str) -> String {
    fence
        .trim()
        .trim_start_matches(['`', '~'])
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// The live region under a running turn's scrollback, `width` columns wide
/// at most and `rows` high at most: the text not yet settled, the running
/// step with the last lines of its output, and a status rule with the busy
/// face, a spinner, the steps and time so far, and the keys.
pub(crate) fn live(
    turn: &Turn,
    pending: &[Line],
    output: &str,
    now: Instant,
    width: usize,
    rows: usize,
) -> Vec<Line> {
    // Never the last column, so no row wraps when the terminal is exact.
    let w = width.saturating_sub(1).max(20);
    let mut body = Vec::new();
    match turn.steps.last().filter(|s| s.mark == Mark::Running) {
        Some(s) => {
            body.push(step_row(s, now, w));
            for l in live_lines(output, 3) {
                body.push(indent().push(
                    Style::Faint,
                    format!("│ {}", tail_fit(&l, w.saturating_sub(GUTTER + 2))),
                ));
            }
        }
        None => {
            let what = match &turn.doing {
                Doing::Thinking => Some("thinking".to_string()),
                Doing::Calling(name) => Some(format!("writing a {name} call")),
                Doing::Waiting => Some("waiting for the model".to_string()),
                Doing::Writing | Doing::Running => None,
            };
            if let Some(what) = what {
                body.push(
                    Line::new()
                        .push(Style::Plain, "  ")
                        .push(Style::Accent, spinner(turn.elapsed(now)))
                        .push(Style::Plain, "    ")
                        .push(Style::Dim, what)
                        .fit(w),
                );
            }
        }
    }
    let room = rows.saturating_sub(1 + body.len());
    let skip = pending.len().saturating_sub(room);
    let mut out: Vec<Line> = pending[skip..].iter().map(|l| l.clone().fit(w)).collect();
    out.extend(body);
    out.push(status(turn, now, w));
    let over = out.len().saturating_sub(rows.max(1));
    out.drain(..over);
    out
}

/// The rule under a running turn: the busy face, a spinner, the steps and
/// time so far, and the keys where they fit.
fn status(turn: &Turn, now: Instant, w: usize) -> Line {
    let since = turn.elapsed(now);
    let left = Line::new()
        .push(Style::Faint, "── ")
        .push(Style::Accent, Face::Busy.glyph())
        .push(Style::Plain, " ")
        .push(Style::Accent, spinner(since))
        .push(
            Style::Dim,
            format!(" {} · {} ", steps(turn.calls()), duration(since)),
        );
    for keys in [
        " what you type waits for the turn · ctrl-c interrupts ──",
        " ctrl-c interrupts ──",
    ] {
        if left.width() + keys.width() < w {
            let fill = w - left.width() - keys.width();
            return left
                .push(Style::Faint, "─".repeat(fill))
                .push(Style::Faint, keys);
        }
    }
    left.fit(w)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{Depth, Palette, INK};
    use dizzi_loop::view::Event;
    use unicode_width::UnicodeWidthStr;

    const P: Palette = Palette {
        theme: &INK,
        depth: Depth::TrueColor,
    };

    fn text(l: &Line) -> String {
        l.0.iter().map(|(_, s)| s.as_str()).collect()
    }

    fn texts(ls: &[Line]) -> Vec<String> {
        ls.iter().map(text).collect()
    }

    /// A turn that ran three calls (the edit's first try failed) and is
    /// running a fourth.
    fn turn_at(t0: Instant) -> Turn {
        let mut t = Turn::new(t0);
        let ms = |n| t0 + Duration::from_millis(n);
        let call = |t: &mut Turn, name: &str, label: &str, at, ok, summary: &str, end| {
            t.apply(
                Event::ToolStart {
                    name: name.into(),
                    label: label.into(),
                },
                ms(at),
            );
            t.apply(
                Event::ToolEnd {
                    ok,
                    summary: if ok { summary.into() } else { String::new() },
                    error: (!ok).then(|| summary.to_string()),
                },
                ms(end),
            );
        };
        call(
            &mut t,
            "bash",
            "python3 -m unittest",
            0,
            true,
            "OK · 1 test",
            700,
        );
        call(&mut t, "read_file", "stats.py", 800, true, "3 lines", 810);
        call(
            &mut t,
            "edit_file",
            "stats.py",
            900,
            false,
            "old_string does not occur in stats.py",
            910,
        );
        t.apply(
            Event::ToolStart {
                name: "bash".into(),
                label: "python3 -m unittest -v".into(),
            },
            ms(1000),
        );
        t
    }

    #[test]
    fn the_gutter_view_is_the_default_and_the_flag_beats_the_env() {
        assert_eq!(ui(None, None), Ok(Ui::Gutter));
        assert_eq!(ui(None, Some("classic")), Ok(Ui::Classic));
        assert_eq!(ui(None, Some("")), Ok(Ui::Gutter));
        assert_eq!(ui(Some("gutter"), Some("classic")), Ok(Ui::Gutter));
        assert_eq!(ui(Some(" Classic "), None), Ok(Ui::Classic));
        let e = ui(Some("cards"), None).unwrap_err();
        assert!(e.contains("gutter, classic"), "{e}");
    }

    #[test]
    fn a_sent_prompt_is_a_you_band_that_wraps_past_the_gutter() {
        let one = you("fix the test", 40);
        assert_eq!(texts(&one), ["▌ you  fix the test"]);
        assert_eq!(one[0].fill(), Some(Band::You));

        let many = you(
            "test_mean fails. Fix it, run python3 -m unittest, and show me the fix.",
            40,
        );
        assert!(many.len() > 1);
        assert!(text(&many[0]).starts_with("▌ you  test_mean"));
        for l in &many[1..] {
            assert!(text(l).starts_with("▌      "), "{:?}", text(l));
        }
        for l in &many {
            assert!(l.width() <= 40);
            assert_eq!(l.fill(), Some(Band::You));
        }
        // An empty message still shows who sent it.
        assert_eq!(texts(&you("", 40)), ["▌ you"]);
    }

    #[test]
    fn finished_steps_are_rows_past_the_gutter() {
        let t0 = Instant::now();
        let t = turn_at(t0);
        let now = t0 + Duration::from_millis(1500);
        let rows: Vec<String> = t
            .steps
            .iter()
            .map(|s| text(&step_row(s, now, 100)))
            .collect();
        assert!(
            rows[0].starts_with("  ✓    bash  python3 -m unittest "),
            "{}",
            rows[0]
        );
        // Half a second or more shows how long it took, after the result.
        assert!(rows[0].ends_with("OK · 1 test  0.7s"), "{}", rows[0]);
        assert!(rows[1].starts_with("  ✓    read  stats.py "), "{}", rows[1]);
        assert!(rows[1].ends_with("3 lines"), "{}", rows[1]);
        assert!(rows[2].starts_with("  ✗    edit  stats.py "), "{}", rows[2]);
        // The running step: its spinner, and its time so far.
        assert!(
            rows[3].contains("bash  python3 -m unittest -v"),
            "{}",
            rows[3]
        );
        assert!(rows[3].ends_with("0.5s"), "{}", rows[3]);
        // Targets line up, so results start in one column.
        let col = |r: &str, what: &str| r.find(what).unwrap();
        assert_eq!(col(&rows[0], "OK"), col(&rows[1], "3 lines"));

        let failed = step_row(&t.steps[2], now, 100);
        assert!(failed
            .0
            .iter()
            .any(|(s, x)| *s == Style::Red && x.contains("old_string does not occur")));
        let running = step_row(&t.steps[3], now, 100);
        assert_eq!(
            running.0[1].0,
            Style::Accent,
            "the spinner: {:?}",
            running.0
        );

        for w in [30, 60] {
            for s in &t.steps {
                assert!(step_row(s, now, w).width() <= w);
            }
        }
    }

    #[test]
    fn a_turn_ends_in_a_receipt_that_puts_the_verdict_on_its_own_line_when_narrow() {
        let r = Receipt {
            face: Face::Verified,
            calls: 5,
            took: Duration::from_secs(38),
            cost: "~$0.03",
            verdict: "verified",
            reason: "python3 -m unittest passed after the last edit",
        };
        let wide = receipt(&r, 120);
        assert_eq!(
            texts(&wide),
            ["[^_^]  5 steps · 38s · ~$0.03 · verified · python3 -m unittest passed after the last edit"]
        );
        assert!(wide[0]
            .0
            .iter()
            .any(|(s, x)| *s == Style::Green && x == "verified"));
        let narrow = receipt(&r, 60);
        assert_eq!(
            texts(&narrow),
            [
                "[^_^]  5 steps · 38s · ~$0.03",
                "       verified · python3 -m unittest passed after the last edit"
            ]
        );
        let quiet = receipt(
            &Receipt {
                face: Face::Idle,
                calls: 1,
                verdict: "",
                reason: "",
                ..r
            },
            120,
        );
        assert_eq!(texts(&quiet), ["[-_-]  1 step · 38s · ~$0.03"]);
    }

    #[test]
    fn text_settles_at_the_blank_line_after_a_paragraph() {
        let mut c = Composer::new(true);
        assert!(c.push("Hello wor", 60).is_empty());
        assert_eq!(texts(&c.pending(60)), ["       Hello wor"]);
        assert!(c.push("ld\n", 60).is_empty());
        // The blank line waits for what follows it, so none is ever left
        // trailing; the live region shows it, so nothing jumps.
        let settled = c.push("\nNext", 60);
        assert_eq!(texts(&settled), ["       Hello world"]);
        assert_eq!(texts(&c.pending(60)), ["", "       Next"]);
        assert_eq!(texts(&c.finish(60)), ["", "       Next"]);
        assert!(c.pending(60).is_empty());
        assert!(c.shown());
        assert!(!Composer::new(true).shown());
    }

    #[test]
    fn blank_lines_settle_once_and_never_lead_or_trail() {
        let mut c = Composer::new(true);
        let mut out = c.push("\n\nOne.\n\n\n\nTwo.\n\n", 60);
        out.extend(c.finish(60));
        assert_eq!(texts(&out), ["       One.", "", "       Two."]);
    }

    #[test]
    fn code_settles_line_by_line_from_column_zero_on_a_band() {
        let mut c = Composer::new(true);
        let out = c.push("The fix:\n```python\ndef mean(xs):\n    return 1\n", 60);
        // A blank line between prose and code, whether the text had one.
        assert_eq!(
            texts(&out),
            [
                "       The fix:",
                "",
                "python",
                "def mean(xs):",
                "    return 1"
            ]
        );
        assert_eq!(out[0].fill(), None);
        assert_eq!(out[1].fill(), None);
        for l in &out[2..] {
            assert_eq!(l.fill(), Some(Band::Code));
        }
        assert_eq!(out[2].0[0].0, Style::Dim, "the label");
        // The open line shows as code while it streams.
        c.push("    ret", 60);
        let pending = c.pending(60);
        assert_eq!(texts(&pending), ["    ret"]);
        assert_eq!(pending[0].fill(), Some(Band::Code));
        let end = c.push("urn 2\n```\nDone.\n", 60);
        assert_eq!(texts(&end), ["    return 2", ""]);
        assert_eq!(end[1].fill(), Some(Band::Code), "the band's closing row");
        assert_eq!(texts(&c.finish(60)), ["", "       Done."]);
    }

    #[test]
    fn a_diff_block_paints_its_added_and_removed_lines() {
        let mut c = Composer::new(true);
        let out = c.push("```diff\n-    return a\n+    return b\n def\n```\n", 60);
        assert_eq!(out[0].0[0], (Style::Dim, "diff".to_string()));
        assert_eq!(out[1].fill(), Some(Band::Del));
        assert_eq!(out[1].0[0], (Style::Red, "-    return a".to_string()));
        assert_eq!(out[2].fill(), Some(Band::Add));
        assert_eq!(out[2].0[0], (Style::Green, "+    return b".to_string()));
        assert_eq!(out[3].fill(), Some(Band::Code));
    }

    #[test]
    fn without_color_code_keeps_its_fences_and_has_no_band() {
        let mut c = Composer::new(false);
        let mut out = c.push("```python\ndef f():\n```\n", 60);
        out.extend(c.finish(60));
        assert_eq!(texts(&out), ["```python", "def f():", "```"]);
        assert!(out.iter().all(|l| l.fill().is_none()));
    }

    #[test]
    fn tables_are_columns_without_pipes_or_records_when_too_wide() {
        let t = "| Input | Today |\n|---|---|\n| `[]` | ZeroDivisionError |";
        assert_eq!(
            texts(&prose(t, 60)),
            [
                "       Input   Today",
                "       ─────────────────────────",
                "       []      ZeroDivisionError",
            ]
        );
        assert_eq!(
            texts(&prose(t, 30)),
            ["       []", "         Today  ZeroDivisionError"]
        );
    }

    #[test]
    fn headings_get_a_rule_and_bullets_the_accent() {
        let out = prose("## Edge cases\n\n- one\n- two", 60);
        assert_eq!(
            texts(&out),
            [
                "       Edge cases",
                "       ──────────",
                "",
                "       • one",
                "       • two"
            ]
        );
        assert!(out[3]
            .0
            .iter()
            .any(|(s, x)| *s == Style::Accent && x == "•"));
    }

    #[test]
    fn the_live_region_shows_pending_text_the_running_step_and_a_status_rule() {
        let t0 = Instant::now();
        let t = turn_at(t0);
        let now = t0 + Duration::from_millis(3000);
        let pending = prose("Added the empty check", 80);
        let out = live(&t, &pending, "one\ntwo\nthree\nfour\n", now, 80, 20);
        let rows = texts(&out);
        assert_eq!(rows[0], "       Added the empty check");
        assert!(
            rows[1].contains("bash  python3 -m unittest -v"),
            "{}",
            rows[1]
        );
        assert_eq!(
            &rows[2..5],
            ["       │ two", "       │ three", "       │ four"]
        );
        let rule = rows.last().unwrap();
        assert!(rule.starts_with("── [o_o] "), "{rule}");
        assert!(rule.contains(" 4 steps · 3.0s "), "{rule}");
        assert!(rule.ends_with("ctrl-c interrupts ──"), "{rule}");
        // Finished steps are in scrollback already, not here.
        assert!(!rows.iter().any(|r| r.contains("read  stats.py")));
        for l in &out {
            assert!(l.width() < 80, "{:?}", text(l));
        }
        // Too short a region keeps the newest pending lines and the rule.
        let tall = prose("a\n\nb\n\nc\n\nd\n\ne", 80);
        let short = live(&t, &tall, "", now, 80, 4);
        assert!(short.len() <= 4);
        assert!(text(short.last().unwrap()).starts_with("── [o_o]"));
    }

    #[test]
    fn while_the_model_thinks_the_live_region_says_so() {
        let t0 = Instant::now();
        let mut t = Turn::new(t0);
        t.apply(Event::Thinking, t0);
        let rows = texts(&live(&t, &[], "", t0, 80, 20));
        assert_eq!(rows.len(), 2);
        assert!(rows[0].ends_with(" thinking"), "{}", rows[0]);
        assert!(rows[1].contains(" 0 steps · "), "{}", rows[1]);
    }

    #[test]
    fn the_banner_wraps_at_spaces_past_the_gutter() {
        let first = vec![
            (Style::Accent, "[-_-]".to_string()),
            (Style::Bold, " dizzi 0.0.8".to_string()),
            (
                Style::Dim,
                "  ollama:qwen3:4b · effort not sent · sandbox OFF".to_string(),
            ),
            (Style::Faint, " · ~/projects/stats-demo".to_string()),
        ];
        let second =
            "instructions: none (no ~/.dizzi/AGENTS.md) · transcript 031bcaed · ctrl-c interrupts";
        let out = banner(&first, second, 60);
        let rows = texts(&out);
        assert!(
            rows[0].starts_with("[-_-] dizzi 0.0.8  ollama:qwen3:4b"),
            "{rows:?}"
        );
        for r in &rows[1..] {
            assert!(
                r.starts_with("       ") && !r.starts_with("        "),
                "{r:?}"
            );
        }
        for l in &out {
            assert!(l.width() < 60, "{:?}", text(l));
        }
        // Words stay whole: the path and "transcript" each sit on one row.
        assert!(rows.iter().any(|r| r.contains("~/projects/stats-demo")));
        assert!(rows.iter().any(|r| r.contains("transcript 031bcaed")));
        // Wide enough, two lines.
        assert_eq!(banner(&first, "transcript 031bcaed", 200).len(), 2);
    }

    #[test]
    fn a_band_paints_to_the_edge_without_writing_spaces() {
        let l = Line::new().push(Style::Plain, "def f():").band(Band::Code);
        let s = l.render(Some(P));
        assert!(s.starts_with("\x1b[48;2;42;42;42m"), "{s:?}");
        assert!(s.ends_with("def f():\x1b[K\x1b[0m"), "{s:?}");
        // A styled span sets the band again after its reset.
        let d = Line::new().push(Style::Green, "+ b").band(Band::Add);
        assert!(d.render(Some(P)).contains("\x1b[0m\x1b[48;2;14;42;23m"));
        // Without color, just the text.
        assert_eq!(l.render(None), "def f():");
        assert_eq!(l.width(), "def f():".width());
        // Cutting a banded line keeps its band.
        assert_eq!(l.fit(4).fill(), Some(Band::Code));
    }
}
