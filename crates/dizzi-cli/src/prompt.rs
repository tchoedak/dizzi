//! The REPL's prompt at a terminal. While the human types, the terminal is
//! in raw mode and the editor (`editor.rs`) owns it: no line-length limit,
//! pastes keep their newlines, arrows and history work. While a turn runs
//! it is back in its normal mode, so Ctrl-C reaches dizzi as SIGINT and
//! output wraps as usual.

use std::io::{self, Write};
use std::time::Duration;

use crossterm::cursor::{MoveDown, MoveToColumn, MoveUp};
use crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use crossterm::terminal::{self, Clear, ClearType};
use crossterm::{execute, queue};

use crate::editor::{layout, Editor, Key, Menu, Outcome};

/// The menu below the prompt, one entry a row: the picked one marked and
/// bright, the rest faint, and a hint of the keys after them.
fn menu_rows(m: &Menu, color: bool) -> Vec<String> {
    let mut rows: Vec<String> = m
        .items
        .iter()
        .enumerate()
        .map(|(i, item)| match (m.selected == Some(i), color) {
            (true, true) => format!("  \x1b[38;5;149m› {item}\x1b[0m"),
            (true, false) => format!("  › {item}"),
            (false, true) => format!("    \x1b[38;5;245m{item}\x1b[0m"),
            (false, false) => format!("    {item}"),
        })
        .collect();
    let hint = "    ↑↓ select · tab completes · enter runs";
    rows.push(if color {
        format!("\x1b[38;5;240m{hint}\x1b[0m")
    } else {
        hint.to_string()
    });
    rows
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
    /// The mascot's face before the prompt; none shows a bare `›`.
    pub face: &'static str,
    /// Draw the face in color.
    pub color: bool,
    /// The model and effort, faint between the face and `›`.
    pub label: String,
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
        self.draw()
    }

    /// Hands the terminal back, leaving the frame on screen and the cursor
    /// on the line below it.
    pub fn end(&mut self) -> io::Result<()> {
        if !self.active {
            return Ok(());
        }
        let mut err = io::stderr();
        if self.last > self.row {
            queue!(err, MoveDown((self.last - self.row) as u16))?;
        }
        write!(err, "\r\n")?;
        execute!(err, DisableBracketedPaste)?;
        terminal::disable_raw_mode()?;
        self.active = false;
        Ok(())
    }

    /// A line of its own below the prompt, which is then drawn again.
    pub fn note(&mut self, text: &str) -> io::Result<()> {
        self.end()?;
        eprint!("{text}");
        self.begin()
    }

    fn draw(&mut self) -> io::Result<()> {
        let chars = self.editor.chars().to_vec();
        let menu = self.editor.menu();
        self.draw_text(&chars, self.editor.cursor(), menu.as_ref())
    }

    /// The `/commands` the prompt completes, with their arguments.
    pub fn commands(&mut self, commands: Vec<(String, Vec<String>)>) {
        self.editor.commands = commands;
    }

    fn draw_text(&mut self, chars: &[char], cursor: usize, menu: Option<&Menu>) -> io::Result<()> {
        // Some terminals (an editor's shell, a bare pty) report no size.
        let width = match terminal::size() {
            Ok((w, _)) if w > 0 => w as usize,
            _ => 80,
        };
        let prompt: String = [self.face, self.label.as_str(), "› "]
            .iter()
            .filter(|p| !p.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(" ");
        let mut f = layout(&prompt, chars, cursor, width);
        if self.color {
            let mut styled = String::new();
            if !self.face.is_empty() {
                styled.push_str(&format!("\x1b[1;38;5;149m{}\x1b[0m ", self.face));
            }
            if !self.label.is_empty() {
                styled.push_str(&format!("\x1b[38;5;240m{}\x1b[0m ", self.label));
            }
            styled.push_str("\x1b[38;5;245m›\x1b[0m ");
            f.rows[0] = f.rows[0].replacen(&prompt, &styled, 1);
        }
        if let Some(m) = menu {
            f.rows.extend(menu_rows(m, self.color));
        }
        let mut err = io::stderr();
        queue!(err, MoveToColumn(0))?;
        if self.row > 0 {
            queue!(err, MoveUp(self.row as u16))?;
        }
        queue!(err, Clear(ClearType::FromCursorDown))?;
        write!(err, "{}", f.rows.join("\r\n"))?;
        let last = f.rows.len() - 1;
        if last > f.cursor.0 {
            queue!(err, MoveUp((last - f.cursor.0) as u16))?;
        }
        queue!(err, MoveToColumn(f.cursor.1 as u16))?;
        err.flush()?;
        self.row = f.cursor.0;
        self.last = last;
        Ok(())
    }

    /// Waits up to `wait` for input and handles everything that arrived.
    pub fn read(&mut self, wait: Duration) -> io::Result<Read> {
        if !event::poll(wait)? {
            return Ok(Read::Idle);
        }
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
                        self.draw_text(&chars, chars.len(), None)?;
                        self.end()?;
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
