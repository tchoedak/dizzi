//! The REPL's prompt at a terminal. While the human types, the terminal is
//! in raw mode and the editor (`editor.rs`) owns it: no line-length limit,
//! pastes keep their newlines, arrows and history work. While a turn runs
//! it is back in its normal mode, so Ctrl-C reaches dizzi as SIGINT and
//! output wraps as usual.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use crossterm::cursor::{MoveDown, MoveToColumn, MoveUp};
use crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use crossterm::terminal::{self, Clear, ClearType};
use crossterm::{execute, queue};

use crate::editor::{layout, Command, Editor, Key, Menu, Outcome};
use crate::focus::{Line, Style};
use crate::mascot::{breath, zs};
use crate::theme::Palette;

/// The most rows the menu shows; a longer list scrolls with the pick, so
/// a host with two hundred models does not fill the screen.
pub const MENU_MAX: usize = 8;

/// The menu below the prompt, one entry a row, each cut to `width`: the
/// picked one marked and bright, the rest dim, then how many are not shown,
/// the note, and a hint of the keys. A list longer than `MENU_MAX` draws a
/// window that keeps the picked row on screen.
fn menu_rows(m: &Menu, width: usize) -> Vec<Line> {
    let w = width.saturating_sub(1);
    let first = match m.selected {
        Some(i) if m.items.len() > MENU_MAX => i.saturating_sub(MENU_MAX - 1),
        _ => 0,
    };
    let shown = &m.items[first..(first + MENU_MAX).min(m.items.len())];
    let mut rows: Vec<Line> = shown
        .iter()
        .enumerate()
        .map(|(k, c)| {
            if m.selected == Some(first + k) {
                Line::new().push(Style::Accent, format!("  › {}", c.label))
            } else {
                Line::new().push(Style::Dim, format!("    {}", c.label))
            }
            .fit(w)
        })
        .collect();
    if m.items.len() > MENU_MAX {
        rows.push(
            Line::new()
                .push(
                    Style::Faint,
                    format!("    {} more · type to narrow", m.items.len() - shown.len()),
                )
                .fit(w),
        );
    }
    if let Some(n) = &m.note {
        rows.push(Line::new().push(Style::Faint, format!("    {n}")).fit(w));
    }
    if !m.items.is_empty() {
        rows.push(
            Line::new()
                .push(Style::Faint, "    ↑↓ select · tab completes · enter runs")
                .fit(w),
        );
    }
    rows
}

/// The keys the status row hints at while the human types.
const HINT: &str = "/ commands · \\⏎ newline";

/// The row above the message: the face and its z's (breath frame `zs`),
/// the model and effort, and the hint at the right edge where it fits.
/// Without a face, just the model and effort.
fn status_row(face: &str, frame: Option<usize>, label: &str, hint: bool, width: usize) -> Line {
    let mut l = Line::new();
    if !face.is_empty() {
        l = l.push(Style::Accent, face);
        if let Some(n) = frame {
            l.0.extend(zs(n).0);
        }
        l = l.push(Style::Plain, " ");
    }
    l = l.push(Style::Faint, label);
    let room = width.saturating_sub(l.width() + HINT.chars().count());
    if hint && room >= 2 {
        l = l
            .push(Style::Plain, " ".repeat(room))
            .push(Style::Faint, HINT);
    }
    l
}

/// The gutter view's status row: a rule with the face and its z's, the
/// label, and the hint at its end where it fits. Never the last column, so
/// it does not wrap in a terminal exactly its width.
fn rule_row(face: &str, frame: Option<usize>, label: &str, hint: bool, width: usize) -> Line {
    let w = width.saturating_sub(1);
    let mut l = Line::new().push(Style::Faint, "── ");
    if !face.is_empty() {
        l = l.push(Style::Accent, face);
        if let Some(n) = frame {
            l.0.extend(zs(n).0);
        }
        l = l.push(Style::Plain, " ");
    }
    l = l.push(Style::Faint, format!("{label} "));
    let end = if hint {
        format!(" {HINT} ──")
    } else {
        " ──".to_string()
    };
    match w.checked_sub(l.width() + end.chars().count()) {
        Some(fill) if fill >= 1 => l
            .push(Style::Faint, "─".repeat(fill))
            .push(Style::Faint, end),
        _ => l.fit(w),
    }
}

/// A row of the message, with its `›` styled.
fn text_row(row: &str, sent: bool) -> Line {
    match row.strip_prefix('›') {
        Some(rest) => Line::new()
            .push(if sent { Style::Dim } else { Style::Accent }, "›")
            .push(Style::Plain, rest),
        None => Line::new().push(Style::Plain, row),
    }
}

pub enum Read {
    Submit(String),
    Interrupt,
    Eof,
    /// Nothing finished within the wait.
    Idle,
}

#[derive(Default)]
pub struct Terminal {
    editor: Editor,
    /// The mascot's face on the status row; none shows no face or z's.
    pub face: &'static str,
    /// The colors to draw in; none draws plain text, and the z's stay
    /// still.
    pub paint: Option<Palette>,
    /// The model and effort, faint on the status row.
    pub label: String,
    /// Draw the gutter view: the status row as a rule, and a sent message
    /// as the "you" band scrollback keeps.
    pub gutter: bool,
    /// The z's breathe forever instead of going still (the ablation,
    /// `DIZZI_BREATH=forever`).
    pub breathe_forever: bool,
    /// The last key, or when the prompt was shown: the z's rest after it.
    quiet_since: Option<Instant>,
    /// The breath frame on screen.
    frame: usize,
    /// Whether the prompt is drawn and the terminal raw.
    active: bool,
    /// The frame row the cursor is on, counted from the prompt's row.
    row: usize,
    /// The frame's last row.
    last: usize,
}

/// What a key event means to the editor; `more` is whether input is
/// already waiting behind it.
fn key(k: KeyEvent, more: bool) -> Option<Key> {
    if k.kind != KeyEventKind::Press {
        return None;
    }
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    Some(match k.code {
        KeyCode::Char(c) if ctrl => match c {
            'c' => Key::Interrupt,
            'd' => Key::Eof,
            'u' => Key::KillLine,
            'w' => Key::KillWord,
            'a' => Key::Home,
            'e' => Key::End,
            'b' => Key::Left,
            'f' => Key::Right,
            'j' => Key::Enter { more: true },
            _ => return None,
        },
        KeyCode::Char(c) => Key::Char(c),
        KeyCode::Tab => Key::Tab,
        KeyCode::Enter if k.modifiers.contains(KeyModifiers::ALT) => Key::Enter { more: true },
        KeyCode::Enter => Key::Enter { more },
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Delete => Key::Delete,
        KeyCode::Left => Key::Left,
        KeyCode::Right => Key::Right,
        KeyCode::Home => Key::Home,
        KeyCode::End => Key::End,
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        _ => return None,
    })
}

impl Terminal {
    /// Shows the prompt, with any message a wake interrupted, and takes the
    /// terminal. Does nothing if it is already shown.
    pub fn begin(&mut self) -> io::Result<()> {
        if self.active {
            return Ok(());
        }
        let mut err = io::stderr();
        writeln!(err)?;
        terminal::enable_raw_mode()?;
        self.active = true;
        execute!(err, EnableBracketedPaste)?;
        self.row = 0;
        self.last = 0;
        self.quiet_since = Some(Instant::now());
        self.draw()
    }

    /// Hands the terminal back, leaving the frame on screen as scrollback
    /// keeps a sent message (no hint, the z's still), and the cursor on
    /// the line below it.
    pub fn end(&mut self) -> io::Result<()> {
        if !self.active {
            return Ok(());
        }
        if self.gutter {
            // Nothing was sent: no band is left for it.
            return self.set_aside();
        }
        let chars = self.editor.chars().to_vec();
        self.draw_text(&chars, chars.len(), None, true)?;
        self.leave()
    }

    /// Hands the terminal back with the frame as drawn, the cursor on the
    /// line below it.
    fn leave(&mut self) -> io::Result<()> {
        let mut err = io::stderr();
        if self.last > self.row {
            queue!(err, MoveDown((self.last - self.row) as u16))?;
        }
        write!(err, "\r\n")?;
        self.release()
    }

    /// Hands the terminal back with the frame erased and the cursor where
    /// it began. What was typed stays in the editor and is drawn again at
    /// the next `begin`, so no stale copy of the prompt stays above it.
    pub fn set_aside(&mut self) -> io::Result<()> {
        if !self.active {
            return Ok(());
        }
        let mut buf: Vec<u8> = Vec::new();
        queue!(buf, MoveToColumn(0))?;
        if self.row > 0 {
            queue!(buf, MoveUp(self.row as u16))?;
        }
        queue!(buf, Clear(ClearType::FromCursorDown))?;
        let mut err = io::stderr().lock();
        err.write_all(&buf)?;
        err.flush()?;
        drop(err);
        self.release()
    }

    fn release(&mut self) -> io::Result<()> {
        execute!(io::stderr(), DisableBracketedPaste)?;
        terminal::disable_raw_mode()?;
        self.active = false;
        self.row = 0;
        self.last = 0;
        Ok(())
    }

    /// A line of its own where the prompt was, which is then drawn again
    /// below it.
    pub fn note(&mut self, text: &str) -> io::Result<()> {
        self.set_aside()?;
        eprint!("{text}");
        self.begin()
    }

    fn draw(&mut self) -> io::Result<()> {
        let chars = self.editor.chars().to_vec();
        let menu = self.editor.menu();
        self.draw_text(&chars, self.editor.cursor(), menu.as_ref(), false)
    }

    /// The breath frame now: still without color, or without a face.
    fn breath_now(&self) -> usize {
        match (self.paint, self.face.is_empty(), self.quiet_since) {
            (Some(_), false, Some(t)) => breath(t.elapsed(), self.breathe_forever),
            _ => 0,
        }
    }

    /// The `/commands` the prompt completes. A menu on screen is drawn
    /// again with them.
    pub fn commands(&mut self, commands: Vec<Command>) -> io::Result<()> {
        self.editor.commands = commands;
        if self.active {
            self.draw()?;
        }
        Ok(())
    }

    /// Draws the status row, the message and the menu, and puts the
    /// cursor in the message. A `sent` message is drawn as it stays in
    /// scrollback: no hint, the z's still.
    fn draw_text(
        &mut self,
        chars: &[char],
        cursor: usize,
        menu: Option<&Menu>,
        sent: bool,
    ) -> io::Result<()> {
        // Some terminals (an editor's shell, a bare pty) report no size.
        let width = match terminal::size() {
            Ok((w, _)) if w > 0 => w as usize,
            _ => 80,
        };
        self.frame = if sent { 0 } else { self.breath_now() };
        if sent && self.gutter {
            return self.draw_sent(chars, width);
        }
        let f = layout(chars, cursor, width);
        let status = if self.gutter { rule_row } else { status_row };
        let mut rows = vec![status(
            self.face,
            Some(self.frame),
            &self.label,
            !sent,
            width,
        )];
        rows.extend(f.rows.iter().map(|r| text_row(r, sent)));
        if let Some(m) = menu {
            rows.extend(menu_rows(m, width));
        }
        // The frame goes out in one write, inside synchronized output where
        // the terminal has it, so a redraw for the z's never shows a
        // cleared row, even on a terminal without synchronized output.
        let mut buf: Vec<u8> = Vec::new();
        write!(buf, "\x1b[?2026h")?;
        queue!(buf, MoveToColumn(0))?;
        if self.row > 0 {
            queue!(buf, MoveUp(self.row as u16))?;
        }
        queue!(buf, Clear(ClearType::FromCursorDown))?;
        let drawn: Vec<String> = rows.iter().map(|l| l.render(self.paint)).collect();
        write!(buf, "{}", drawn.join("\r\n"))?;
        let last = rows.len() - 1;
        // The message starts below the status row.
        let cursor_row = f.cursor.0 + 1;
        if last > cursor_row {
            queue!(buf, MoveUp((last - cursor_row) as u16))?;
        }
        queue!(buf, MoveToColumn(f.cursor.1 as u16))?;
        write!(buf, "\x1b[?2026l")?;
        let mut err = io::stderr().lock();
        err.write_all(&buf)?;
        err.flush()?;
        self.row = cursor_row;
        self.last = last;
        Ok(())
    }

    /// The gutter view's sent message: the frame replaced by the "you"
    /// band, the cursor on its last row.
    fn draw_sent(&mut self, chars: &[char], width: usize) -> io::Result<()> {
        let text: String = chars.iter().collect();
        let rows = crate::gutter::you(&text, width);
        let mut buf: Vec<u8> = Vec::new();
        write!(buf, "\x1b[?2026h")?;
        queue!(buf, MoveToColumn(0))?;
        if self.row > 0 {
            queue!(buf, MoveUp(self.row as u16))?;
        }
        queue!(buf, Clear(ClearType::FromCursorDown))?;
        let drawn: Vec<String> = rows.iter().map(|l| l.render(self.paint)).collect();
        write!(buf, "{}", drawn.join("\r\n"))?;
        write!(buf, "\x1b[?2026l")?;
        let mut err = io::stderr().lock();
        err.write_all(&buf)?;
        err.flush()?;
        self.row = rows.len().saturating_sub(1);
        self.last = self.row;
        Ok(())
    }

    /// Waits up to `wait` for input and handles everything that arrived.
    pub fn read(&mut self, wait: Duration) -> io::Result<Read> {
        if !event::poll(wait)? {
            // Nothing typed: the z's move on when their frame changes.
            if self.active && self.breath_now() != self.frame {
                self.draw()?;
            }
            return Ok(Read::Idle);
        }
        self.quiet_since = Some(Instant::now());
        loop {
            let ev = event::read()?;
            let more = event::poll(Duration::ZERO)?;
            let k = match ev {
                Event::Key(k) => key(k, more),
                Event::Paste(s) => Some(Key::Paste(s)),
                Event::Resize(..) => None,
                _ => None,
            };
            if let Some(k) = k {
                match self.editor.key(k) {
                    Outcome::Edited => {}
                    Outcome::Submit(t) => {
                        // Input handled in one burst (a paste) was never
                        // drawn; the message stays on screen as sent.
                        let chars: Vec<char> = t.chars().collect();
                        // The editor has already let the message go, so
                        // the frame is left as drawn here, not redrawn.
                        self.draw_text(&chars, chars.len(), None, true)?;
                        self.leave()?;
                        return Ok(Read::Submit(t));
                    }
                    Outcome::Interrupt => return Ok(Read::Interrupt),
                    Outcome::Eof => {
                        self.end()?;
                        return Ok(Read::Eof);
                    }
                }
            }
            if !more {
                self.draw()?;
                return Ok(Read::Idle);
            }
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(l: &Line) -> String {
        l.0.iter().map(|(_, s)| s.as_str()).collect()
    }

    fn menu(n: usize, selected: Option<usize>) -> Menu {
        Menu {
            start: 0,
            items: (0..n)
                .map(|i| crate::editor::Choice {
                    value: format!("m{i}"),
                    label: format!("m{i} label"),
                })
                .collect(),
            selected,
            note: None,
        }
    }

    #[test]
    fn a_long_menu_draws_a_window_that_keeps_the_pick_on_screen() {
        let rows = menu_rows(&menu(MENU_MAX + 4, None), 80);
        assert_eq!(rows.len(), MENU_MAX + 2, "the window, the count, the hint");
        assert_eq!(text(&rows[0]), "    m0 label");
        assert_eq!(text(&rows[MENU_MAX]), "    4 more · type to narrow");
        let rows = menu_rows(&menu(MENU_MAX + 4, Some(MENU_MAX + 2)), 80);
        let t = text(&rows[MENU_MAX - 1]);
        assert_eq!(t, "  › m10 label");
        assert_eq!(text(&rows[0]), "    m3 label");
    }

    #[test]
    fn menu_rows_fit_the_terminal_and_a_note_shows_without_choices() {
        let mut m = menu(1, Some(0));
        m.items[0].label = "x".repeat(200);
        for r in menu_rows(&m, 40) {
            assert!(r.width() <= 39, "{}", text(&r));
        }
        let m = Menu {
            start: 0,
            items: Vec::new(),
            selected: None,
            note: Some("listing models ...".into()),
        };
        let rows = menu_rows(&m, 80);
        assert_eq!(rows.len(), 1, "the note alone, no key hint");
        assert_eq!(text(&rows[0]), "    listing models ...");
    }

    #[test]
    fn the_gutter_prompt_row_is_a_rule_that_never_reaches_the_last_column() {
        let r = rule_row("[-_-]", None, "sonnet · ctx 9.8k · ~$0.04", true, 80);
        let t = text(&r);
        assert!(
            t.starts_with("── [-_-] sonnet · ctx 9.8k · ~$0.04 ─"),
            "{t}"
        );
        assert!(t.ends_with(" / commands · \\⏎ newline ──"), "{t}");
        assert_eq!(r.width(), 79);
        // A sent message's row has no hint.
        let sent = text(&rule_row("[-_-]", None, "sonnet", false, 40));
        assert!(sent.ends_with("─ ──"), "{sent}");
        assert!(!sent.contains("commands"));
        // Too narrow for the hint: cut, never wider than the terminal less one.
        let narrow = rule_row("[-_-]", None, "a model label far too long to fit", true, 30);
        assert!(narrow.width() <= 29, "{}", text(&narrow));
    }
}
