//! The REPL's line editor at a terminal: the message being typed, its
//! cursor and the session's prompt history, and how it is laid out on
//! screen. Pure; `prompt.rs` reads the keys and draws the frame.
//!
//! A message may span lines. A paste keeps its newlines (bracketed paste,
//! or for a terminal without it, an Enter with more input already waiting),
//! and `\` before Enter starts a new line.

use unicode_width::UnicodeWidthChar;

/// What the human pressed, after the terminal's encoding is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Paste(String),
    /// `more` is whether input was already waiting behind it: then it is a
    /// line break inside a paste, not a submit.
    Enter {
        more: bool,
    },
    Backspace,
    Delete,
    Left,
    Right,
    Home,
    End,
    Up,
    Down,
    /// Completes a `/command` or its argument from the menu; elsewhere a
    /// tab character.
    Tab,
    /// Ctrl-U: delete to the start of the line.
    KillLine,
    /// Ctrl-W: delete the word before the cursor.
    KillWord,
    Interrupt,
    /// Ctrl-D.
    Eof,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Edited,
    Submit(String),
    /// Ctrl-C on an empty message.
    Interrupt,
    /// Ctrl-D on an empty message.
    Eof,
}

#[derive(Debug, Default)]
pub struct Editor {
    buf: Vec<char>,
    cursor: usize,
    history: Vec<String>,
    /// The history entry shown, if the human moved into it.
    browsing: Option<usize>,
    /// What was being typed before browsing.
    draft: Vec<char>,
    /// The `/commands` the menu offers, each with the arguments it takes
    /// (none for a command without one).
    pub commands: Vec<(String, Vec<String>)>,
    /// The menu entry Up and Down moved to, if any.
    selected: Option<usize>,
}

/// The completions for what is typed: the word being completed starts at
/// `start` in the buffer, `items` are the candidates and `selected` the one
/// Up or Down picked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Menu {
    pub start: usize,
    pub items: Vec<String>,
    pub selected: Option<usize>,
}

impl Editor {
    pub fn text(&self) -> String {
        self.buf.iter().collect()
    }

    pub fn chars(&self) -> &[char] {
        &self.buf
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    fn insert(&mut self, s: &str) {
        for c in s.chars() {
            self.buf.insert(self.cursor, c);
            self.cursor += 1;
        }
    }

    fn line_start(&self) -> usize {
        self.buf[..self.cursor]
            .iter()
            .rposition(|c| *c == '\n')
            .map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.buf[self.cursor..]
            .iter()
            .position(|c| *c == '\n')
            .map_or(self.buf.len(), |i| self.cursor + i)
    }

    fn show(&mut self, chars: Vec<char>) {
        self.buf = chars;
        self.cursor = self.buf.len();
    }

    /// The menu for a one-line `/command` with the cursor at its end: the
    /// commands that start with what is typed, or once a command that takes
    /// an argument and a space are typed, its arguments that start with the
    /// rest. None when nothing matches or the only match is already typed.
    pub fn menu(&self) -> Option<Menu> {
        if self.cursor != self.buf.len()
            || self.buf.first() != Some(&'/')
            || self.buf.contains(&'\n')
        {
            return None;
        }
        let text = self.text();
        let (start, word, pool): (usize, &str, Vec<&String>) = match text.split_once(' ') {
            None => (
                0,
                text.as_str(),
                self.commands.iter().map(|(c, _)| c).collect(),
            ),
            Some((cmd, rest)) => {
                let rest = rest.trim_start();
                if rest.contains(char::is_whitespace) {
                    return None;
                }
                let args = &self.commands.iter().find(|(c, _)| c == cmd)?.1;
                (
                    text.chars().count() - rest.chars().count(),
                    rest,
                    args.iter().collect(),
                )
            }
        };
        let items: Vec<String> = pool
            .into_iter()
            .filter(|c| c.starts_with(word))
            .cloned()
            .collect();
        if items.is_empty() || (items.len() == 1 && items[0] == word) {
            return None;
        }
        let selected = self.selected.filter(|i| *i < items.len());
        Some(Menu {
            start,
            items,
            selected,
        })
    }

    /// Replaces the word being completed with `item`; a command that takes
    /// an argument gets a space, so its arguments show next.
    fn accept(&mut self, start: usize, item: &str) {
        self.buf.truncate(start);
        self.buf.extend(item.chars());
        if start == 0
            && self
                .commands
                .iter()
                .any(|(c, a)| c == item && !a.is_empty())
        {
            self.buf.push(' ');
        }
        self.cursor = self.buf.len();
        self.selected = None;
    }

    pub fn key(&mut self, k: Key) -> Outcome {
        let menu = self.menu();
        match (&k, &menu) {
            (Key::Up | Key::Down, Some(m)) => {
                let n = m.items.len();
                self.selected = Some(match (m.selected, &k) {
                    (None, Key::Down) => 0,
                    (None, _) => n - 1,
                    (Some(i), Key::Down) => (i + 1) % n,
                    (Some(i), _) => (i + n - 1) % n,
                });
                return Outcome::Edited;
            }
            (Key::Tab, Some(m)) => {
                let item = m.items[m.selected.unwrap_or(0)].clone();
                self.accept(m.start, &item);
                return Outcome::Edited;
            }
            (Key::Enter { more: false }, Some(m)) if m.selected.is_some() => {
                let item = m.items[m.selected.unwrap_or(0)].clone();
                self.accept(m.start, &item);
                // A command picked from the menu that takes an argument
                // shows its arguments rather than running bare.
                if self.buf.last() == Some(&' ') {
                    return Outcome::Edited;
                }
            }
            _ => {}
        }
        if !matches!(k, Key::Up | Key::Down) {
            self.selected = None;
        }
        match k {
            Key::Tab => self.insert("\t"),
            Key::Char(c) => self.insert(&c.to_string()),
            Key::Paste(s) => self.insert(&s.replace("\r\n", "\n").replace('\r', "\n")),
            Key::Enter { more: true } => self.insert("\n"),
            Key::Enter { more: false } => {
                if self.cursor > 0 && self.buf[self.cursor - 1] == '\\' {
                    self.buf[self.cursor - 1] = '\n';
                    return Outcome::Edited;
                }
                let text = self.text();
                if !text.trim().is_empty() && self.history.last() != Some(&text) {
                    self.history.push(text.clone());
                }
                self.buf.clear();
                self.cursor = 0;
                self.browsing = None;
                return Outcome::Submit(text);
            }
            Key::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                self.buf.remove(self.cursor);
            }
            Key::Delete if self.cursor < self.buf.len() => {
                self.buf.remove(self.cursor);
            }
            Key::Backspace | Key::Delete => {}
            Key::Left => self.cursor = self.cursor.saturating_sub(1),
            Key::Right => self.cursor = (self.cursor + 1).min(self.buf.len()),
            Key::Home => self.cursor = self.line_start(),
            Key::End => self.cursor = self.line_end(),
            Key::Up if !self.history.is_empty() => {
                let i = match self.browsing {
                    None => {
                        self.draft = self.buf.clone();
                        self.history.len() - 1
                    }
                    Some(i) => i.saturating_sub(1),
                };
                self.browsing = Some(i);
                self.show(self.history[i].chars().collect());
            }
            Key::Down => match self.browsing {
                Some(i) if i + 1 < self.history.len() => {
                    self.browsing = Some(i + 1);
                    self.show(self.history[i + 1].chars().collect());
                }
                Some(_) => {
                    self.browsing = None;
                    let draft = std::mem::take(&mut self.draft);
                    self.show(draft);
                }
                None => {}
            },
            Key::Up => {}
            Key::KillLine => {
                let start = self.line_start();
                self.buf.drain(start..self.cursor);
                self.cursor = start;
            }
            Key::KillWord => {
                let mut start = self.cursor;
                while start > 0 && self.buf[start - 1].is_whitespace() {
                    start -= 1;
                }
                while start > 0 && !self.buf[start - 1].is_whitespace() {
                    start -= 1;
                }
                self.buf.drain(start..self.cursor);
                self.cursor = start;
            }
            Key::Interrupt if self.buf.is_empty() => return Outcome::Interrupt,
            // Ctrl-C with text typed clears it, as a shell does.
            Key::Interrupt => {
                self.buf.clear();
                self.cursor = 0;
                self.browsing = None;
            }
            Key::Eof if self.buf.is_empty() => return Outcome::Eof,
            Key::Eof => return self.key(Key::Delete),
        }
        Outcome::Edited
    }
}

/// Columns a tab takes on screen.
const TAB: &str = "    ";

/// The message as screen rows: the prompt before the first line, an indent
/// of the same width before the rest, wrapped at `width` columns. Tabs show
/// as spaces; control characters take no room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub rows: Vec<String>,
    /// Where the cursor goes: (row, column).
    pub cursor: (usize, usize),
}

pub fn layout(prompt: &str, text: &[char], cursor: usize, width: usize) -> Frame {
    let width = width.max(4);
    let indent_w: usize = prompt.chars().map(|c| c.width().unwrap_or(0)).sum();
    let indent = " ".repeat(indent_w);
    let mut rows = vec![prompt.to_string()];
    let mut col = indent_w;
    let mut at = (0, col);
    for (i, &c) in text.iter().enumerate() {
        let w = if c == '\t' {
            TAB.len()
        } else {
            c.width().unwrap_or(0)
        };
        if c != '\n' && col + w > width {
            rows.push(String::new());
            col = 0;
        }
        if i == cursor {
            at = (rows.len() - 1, col);
        }
        if c == '\n' {
            rows.push(indent.clone());
            col = indent_w;
            continue;
        }
        let row = rows.last_mut().expect("a row");
        match c {
            '\t' => row.push_str(TAB),
            c if c.is_control() => {}
            c => row.push(c),
        }
        col += w;
    }
    if cursor >= text.len() {
        // A cursor past a full row starts the next one.
        if col >= width {
            rows.push(String::new());
            col = 0;
        }
        at = (rows.len() - 1, col);
    }
    Frame { rows, cursor: at }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(e: &mut Editor, s: &str) {
        for c in s.chars() {
            e.key(Key::Char(c));
        }
    }

    #[test]
    fn enter_submits_but_a_paste_and_a_backslash_keep_the_newlines() {
        let mut e = Editor::default();
        e.key(Key::Paste("trace:\r\n  at f\r\n".into()));
        typed(&mut e, "why?\\");
        assert_eq!(e.key(Key::Enter { more: false }), Outcome::Edited);
        // A paste without bracketed paste: Enter with more input behind it.
        typed(&mut e, "a");
        e.key(Key::Enter { more: true });
        typed(&mut e, "b");
        assert_eq!(
            e.key(Key::Enter { more: false }),
            Outcome::Submit("trace:\n  at f\nwhy?\na\nb".into())
        );
        assert_eq!(e.text(), "");
    }

    #[test]
    fn editing_keys_move_and_delete_within_the_line() {
        let mut e = Editor::default();
        typed(&mut e, "one two\nthree four");
        e.key(Key::KillWord);
        assert_eq!(e.text(), "one two\nthree ");
        e.key(Key::Home);
        e.key(Key::Delete);
        assert_eq!(e.text(), "one two\nhree ");
        e.key(Key::Backspace);
        assert_eq!(e.text(), "one twohree ");
        e.key(Key::KillLine);
        assert_eq!((e.text().as_str(), e.cursor()), ("hree ", 0));
        e.key(Key::End);
        e.key(Key::Right);
        assert_eq!(e.cursor(), 5);
    }

    #[test]
    fn up_and_down_walk_the_history_and_return_to_the_draft() {
        let mut e = Editor::default();
        assert_eq!(e.key(Key::Up), Outcome::Edited);
        typed(&mut e, "first");
        e.key(Key::Enter { more: false });
        typed(&mut e, "second");
        e.key(Key::Enter { more: false });
        typed(&mut e, "dra");
        e.key(Key::Up);
        assert_eq!(e.text(), "second");
        e.key(Key::Up);
        e.key(Key::Up);
        assert_eq!(e.text(), "first");
        e.key(Key::Down);
        assert_eq!(e.text(), "second");
        e.key(Key::Down);
        assert_eq!(e.text(), "dra");
    }

    #[test]
    fn ctrl_c_clears_typed_text_and_interrupts_only_when_empty() {
        let mut e = Editor::default();
        typed(&mut e, "oops");
        assert_eq!(e.key(Key::Interrupt), Outcome::Edited);
        assert_eq!(e.text(), "");
        assert_eq!(e.key(Key::Interrupt), Outcome::Interrupt);
        typed(&mut e, "x");
        e.key(Key::Home);
        assert_eq!(e.key(Key::Eof), Outcome::Edited);
        assert_eq!(e.key(Key::Eof), Outcome::Eof);
    }

    fn with_commands() -> Editor {
        let mut e = Editor::default();
        let levels = ["low", "medium", "high"].map(String::from).to_vec();
        e.commands = vec![
            ("/model".into(), Vec::new()),
            ("/effort".into(), levels),
            ("/exit".into(), Vec::new()),
        ];
        e
    }

    fn items(e: &Editor) -> Vec<String> {
        e.menu().map(|m| m.items).unwrap_or_default()
    }

    #[test]
    fn a_slash_lists_the_commands_and_tab_completes_into_effort_levels() {
        let mut e = with_commands();
        typed(&mut e, "/");
        assert_eq!(items(&e), ["/model", "/effort", "/exit"]);
        typed(&mut e, "e");
        assert_eq!(items(&e), ["/effort", "/exit"]);
        e.key(Key::Tab);
        assert_eq!(e.text(), "/effort ");
        assert_eq!(items(&e), ["low", "medium", "high"]);
        typed(&mut e, "m");
        e.key(Key::Tab);
        assert_eq!(e.text(), "/effort medium");
        assert_eq!(e.menu(), None);
        assert_eq!(
            e.key(Key::Enter { more: false }),
            Outcome::Submit("/effort medium".into())
        );
    }

    #[test]
    fn arrows_pick_a_level_and_enter_runs_it() {
        let mut e = with_commands();
        typed(&mut e, "/effort ");
        e.key(Key::Down);
        e.key(Key::Down);
        assert_eq!(e.menu().and_then(|m| m.selected), Some(1));
        e.key(Key::Up);
        e.key(Key::Up);
        assert_eq!(e.menu().and_then(|m| m.selected), Some(2));
        assert_eq!(
            e.key(Key::Enter { more: false }),
            Outcome::Submit("/effort high".into())
        );
        // Enter with nothing picked runs what is typed.
        typed(&mut e, "/effort ");
        assert_eq!(
            e.key(Key::Enter { more: false }),
            Outcome::Submit("/effort ".into())
        );
        // Picking a command that takes an argument shows its levels.
        typed(&mut e, "/ef");
        e.key(Key::Down);
        assert_eq!(e.key(Key::Enter { more: false }), Outcome::Edited);
        assert_eq!(items(&e), ["low", "medium", "high"]);
    }

    #[test]
    fn no_menu_off_a_command_so_tab_and_arrows_keep_their_old_meaning() {
        let mut e = with_commands();
        typed(&mut e, "hi");
        e.key(Key::Tab);
        assert_eq!(e.text(), "hi\t");
        typed(&mut e, "/tmp/x");
        assert_eq!(e.menu(), None);
        e.key(Key::Enter { more: false });
        typed(&mut e, "/effort high");
        assert_eq!(e.menu(), None);
        typed(&mut e, " x");
        assert_eq!(e.menu(), None);
        e.key(Key::Up);
        assert_eq!(e.text(), "hi\t/tmp/x");
    }

    #[test]
    fn layout_wraps_indents_and_places_the_cursor() {
        let text: Vec<char> = "abcdefgh\nxy".chars().collect();
        // Width 6 with a 2-column prompt: 4 characters on the first row.
        let f = layout("› ", &text, text.len(), 6);
        assert_eq!(f.rows, ["› abcd", "efgh", "  xy"]);
        assert_eq!(f.cursor, (2, 4));
        let f = layout("› ", &text, 4, 6);
        assert_eq!(f.cursor, (1, 0));
        // A full last row puts the cursor on a new one.
        let full: Vec<char> = "abcd".chars().collect();
        let f = layout("› ", &full, 4, 6);
        assert_eq!(f.rows, ["› abcd", ""]);
        assert_eq!(f.cursor, (1, 0));
        // Wide characters take two columns and never split.
        let wide: Vec<char> = "ab日本".chars().collect();
        let f = layout("› ", &wide, 4, 7);
        assert_eq!(f.rows, ["› ab日", "本"]);
        assert_eq!(f.cursor, (1, 2));
        let tab: Vec<char> = "\tx".chars().collect();
        assert_eq!(layout("› ", &tab, 2, 20).rows, ["›     x"]);
    }
}
