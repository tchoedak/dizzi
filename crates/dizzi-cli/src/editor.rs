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
    /// The `/commands` the menu offers.
    pub commands: Vec<Command>,
    /// The menu entry Up and Down moved to, if any.
    selected: Option<usize>,
}

/// A `/command` the menu offers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Command {
    pub name: String,
    /// It takes an argument: picking it from the menu adds a space and
    /// shows its choices.
    pub takes_arg: bool,
    /// Its arguments to pick from.
    pub choices: Vec<Choice>,
    /// A row under its choices: that they are still loading, or why some
    /// are missing.
    pub note: Option<String>,
    /// Enter on the bare command opens its choices instead of running it.
    pub picker: bool,
}

impl Command {
    /// A command with no argument.
    pub fn bare(name: &str) -> Command {
        Command {
            name: name.into(),
            ..Command::default()
        }
    }

    /// A command whose arguments are these words, shown as typed.
    pub fn with_words(name: &str, words: impl IntoIterator<Item = String>) -> Command {
        Command {
            name: name.into(),
            takes_arg: true,
            choices: words.into_iter().map(Choice::word).collect(),
            ..Command::default()
        }
    }
}

/// One argument: `value` is what is inserted, `label` what the row shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub value: String,
    pub label: String,
}

impl Choice {
    pub fn word(value: String) -> Choice {
        Choice {
            label: value.clone(),
            value,
        }
    }
}

/// The completions for what is typed: the word being completed starts at
/// `start` in the buffer, `items` are the candidates and `selected` the one
/// Up or Down picked. All of `items` stays in the menu; the rows drawn are
/// a window over it (`crate::prompt`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Menu {
    pub start: usize,
    pub items: Vec<Choice>,
    pub selected: Option<usize>,
    pub note: Option<String>,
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
    /// an argument and a space are typed, its choices whose value starts
    /// with the rest, then those whose value or label holds it anywhere (any
    /// case), so `/model sonnet` finds `anthropic:claude-sonnet-...`. None
    /// when nothing matches and there is no note, or the only match is
    /// already typed.
    pub fn menu(&self) -> Option<Menu> {
        if self.cursor != self.buf.len()
            || self.buf.first() != Some(&'/')
            || self.buf.contains(&'\n')
        {
            return None;
        }
        let text = self.text();
        let (start, items, note) = match text.split_once(' ') {
            None => {
                let items: Vec<Choice> = self
                    .commands
                    .iter()
                    .filter(|c| c.name.starts_with(&text))
                    .map(|c| Choice::word(c.name.clone()))
                    .collect();
                (0, items, None)
            }
            Some((name, rest)) => {
                let rest = rest.trim_start();
                if rest.contains(char::is_whitespace) {
                    return None;
                }
                let cmd = self.commands.iter().find(|c| c.name == name)?;
                let low = rest.to_lowercase();
                let (mut first, mut then) = (Vec::new(), Vec::new());
                for c in &cmd.choices {
                    if c.value.starts_with(rest) {
                        first.push(c.clone());
                    } else if c.value.to_lowercase().contains(&low)
                        || c.label.to_lowercase().contains(&low)
                    {
                        then.push(c.clone());
                    }
                }
                first.extend(then);
                (
                    text.chars().count() - rest.chars().count(),
                    first,
                    cmd.note.clone(),
                )
            }
        };
        let word: String = self.buf[start..].iter().collect();
        if items.len() == 1 && items[0].value == word {
            return None;
        }
        if items.is_empty() && note.is_none() {
            return None;
        }
        let selected = self.selected.filter(|i| *i < items.len());
        Some(Menu {
            start,
            items,
            selected,
            note,
        })
    }

    /// Replaces the word being completed with `item`; a command that takes
    /// an argument gets a space, so its choices show next.
    fn accept(&mut self, start: usize, item: &str) {
        self.buf.truncate(start);
        self.buf.extend(item.chars());
        if start == 0 && self.commands.iter().any(|c| c.name == item && c.takes_arg) {
            self.buf.push(' ');
        }
        self.cursor = self.buf.len();
        self.selected = None;
    }

    pub fn key(&mut self, k: Key) -> Outcome {
        let menu = self.menu();
        match (&k, &menu) {
            (Key::Up | Key::Down, Some(m)) if !m.items.is_empty() => {
                let n = m.items.len();
                self.selected = Some(match (m.selected, &k) {
                    (None, Key::Down) => 0,
                    (None, _) => n - 1,
                    (Some(i), Key::Down) => (i + 1) % n,
                    (Some(i), _) => (i + n - 1) % n,
                });
                return Outcome::Edited;
            }
            (Key::Tab, Some(m)) if !m.items.is_empty() => {
                let item = m.items[m.selected.unwrap_or(0)].value.clone();
                self.accept(m.start, &item);
                return Outcome::Edited;
            }
            (Key::Enter { more: false }, Some(m)) if m.selected.is_some() => {
                let item = m.items[m.selected.unwrap_or(0)].value.clone();
                self.accept(m.start, &item);
                // A command picked from the menu that takes an argument
                // shows its arguments rather than running bare.
                if self.buf.last() == Some(&' ') {
                    return Outcome::Edited;
                }
            }
            _ => {}
        }
        // Enter on a bare picker command opens its choices.
        if k == (Key::Enter { more: false }) {
            let text = self.text();
            let open = self.cursor == self.buf.len()
                && self.commands.iter().any(|c| {
                    c.picker
                        && c.name == text.trim_end()
                        && (!c.choices.is_empty() || c.note.is_some())
                });
            if open {
                self.show(format!("{} ", text.trim_end()).chars().collect());
                self.selected = None;
                return Outcome::Edited;
            }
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

/// The message as screen rows: `› ` before the first, an indent of the
/// same two columns before every other, whether wrapped or after a
/// newline. Rows wrap at spaces, a word wider than a row where the row
/// ends. Tabs show as spaces; control characters take no room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub rows: Vec<String>,
    /// Where the cursor goes: (row, column).
    pub cursor: (usize, usize),
}

/// Columns before the text on every row.
pub const LEAD: usize = 2;
const FIRST: &str = "› ";
const INDENT: &str = "  ";

/// A character drawn on the current row: where it starts in the row's
/// text and on screen, and whether a row may break after it.
struct Cell {
    byte: usize,
    col: usize,
    space: bool,
}

pub fn layout(text: &[char], cursor: usize, width: usize) -> Frame {
    let width = width.max(LEAD + 2);
    let mut rows = vec![FIRST.to_string()];
    let mut cells: Vec<Cell> = Vec::new();
    let mut col = LEAD;
    let mut at = None;
    for (i, &c) in text.iter().enumerate() {
        if c == '\n' {
            if i == cursor {
                at = Some((rows.len() - 1, col));
            }
            rows.push(INDENT.to_string());
            cells.clear();
            col = LEAD;
            continue;
        }
        let (shown, w) = match c {
            '\t' => (TAB, TAB.len()),
            c if c.is_control() => ("", 0),
            c => ("", c.width().unwrap_or(0)),
        };
        if w > 0 && col + w > width {
            if c == ' ' {
                // The space that ends a full row is not drawn.
                rows.push(INDENT.to_string());
                cells.clear();
                col = LEAD;
                if i == cursor {
                    at = Some((rows.len() - 1, col));
                }
                continue;
            }
            // The word being typed moves to the next row whole, if there is
            // a space before it on this row and it fits a row.
            let row = rows.len() - 1;
            let mut next = INDENT.to_string();
            let mut next_col = LEAD;
            if let Some(k) = cells.iter().rposition(|x| x.space) {
                if let Some(start) = cells.get(k + 1) {
                    let tail_w = col - start.col;
                    if LEAD + tail_w + w <= width {
                        next.push_str(&rows[row][start.byte..]);
                        rows[row].truncate(start.byte);
                        next_col = LEAD + tail_w;
                        if let Some((r, ac)) = at {
                            if r == row && ac >= start.col {
                                at = Some((row + 1, LEAD + ac - start.col));
                            }
                        }
                    }
                }
            }
            rows.push(next);
            cells.clear();
            col = next_col;
            // The moved cells are rebuilt from the row's text.
            let r = rows.last().expect("a row");
            let mut c_col = LEAD;
            for (b, ch) in r.char_indices().skip(LEAD) {
                cells.push(Cell {
                    byte: b,
                    col: c_col,
                    space: ch == ' ',
                });
                c_col += ch.width().unwrap_or(0);
            }
        }
        if i == cursor {
            at = Some((rows.len() - 1, col));
        }
        if w == 0 {
            continue;
        }
        let row = rows.last_mut().expect("a row");
        cells.push(Cell {
            byte: row.len(),
            col,
            space: c == ' ',
        });
        if shown.is_empty() {
            row.push(c);
        } else {
            row.push_str(shown);
        }
        col += w;
    }
    if cursor >= text.len() {
        // A cursor past a full row starts the next one.
        if col >= width {
            rows.push(INDENT.to_string());
            col = LEAD;
        }
        at = Some((rows.len() - 1, col));
    }
    Frame {
        rows,
        cursor: at.unwrap_or((0, LEAD)),
    }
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
        let levels = ["low", "medium", "high"].map(String::from);
        e.commands = vec![
            Command::bare("/model"),
            Command::with_words("/effort", levels),
            Command::bare("/exit"),
        ];
        e
    }

    fn items(e: &Editor) -> Vec<String> {
        e.menu()
            .map(|m| m.items.into_iter().map(|c| c.value).collect())
            .unwrap_or_default()
    }

    fn picker(name: &str, choices: &[(&str, &str)], note: Option<&str>) -> Command {
        Command {
            name: name.into(),
            takes_arg: true,
            choices: choices
                .iter()
                .map(|(v, l)| Choice {
                    value: v.to_string(),
                    label: l.to_string(),
                })
                .collect(),
            note: note.map(String::from),
            picker: true,
        }
    }

    #[test]
    fn a_choice_matches_anywhere_in_its_value_or_label_after_the_prefix_matches() {
        let mut e = Editor {
            commands: vec![picker(
                "/model",
                &[
                    ("anthropic:claude-opus-5", "anthropic:claude-opus-5"),
                    (
                        "anthropic:claude-sonnet-5",
                        "anthropic:claude-sonnet-5 (current)",
                    ),
                    ("ollama:sonnet-ish", "ollama:sonnet-ish"),
                ],
                None,
            )],
            ..Editor::default()
        };
        typed(&mut e, "/model SONNET");
        assert_eq!(
            items(&e),
            ["anthropic:claude-sonnet-5", "ollama:sonnet-ish"]
        );
        // A prefix match leads.
        e.key(Key::KillLine);
        typed(&mut e, "/model ollama");
        assert_eq!(items(&e), ["ollama:sonnet-ish"]);
        // The label is matched too: "current" finds the model in use.
        e.key(Key::KillLine);
        typed(&mut e, "/model current");
        assert_eq!(items(&e), ["anthropic:claude-sonnet-5"]);
        // Picking inserts the value, never the label.
        e.key(Key::Down);
        assert_eq!(
            e.key(Key::Enter { more: false }),
            Outcome::Submit("/model anthropic:claude-sonnet-5".into())
        );
    }

    #[test]
    fn enter_on_a_bare_picker_opens_its_choices_and_arrows_pick_one() {
        let mut e = Editor {
            commands: vec![picker(
                "/resume",
                &[
                    ("id-new", "id-new  2m ago  fix the parser"),
                    ("id-old", "id-old  3d ago  add a test"),
                ],
                None,
            )],
            ..Editor::default()
        };
        typed(&mut e, "/resume");
        assert_eq!(e.key(Key::Enter { more: false }), Outcome::Edited);
        assert_eq!(e.text(), "/resume ");
        let m = e.menu().unwrap();
        assert_eq!(m.items[0].label, "id-new  2m ago  fix the parser");
        e.key(Key::Down);
        e.key(Key::Down);
        assert_eq!(
            e.key(Key::Enter { more: false }),
            Outcome::Submit("/resume id-old".into())
        );
        // Typing filters by what the row says.
        typed(&mut e, "/resume parser");
        assert_eq!(items(&e), ["id-new"]);
        // An argument already given runs as typed.
        e.key(Key::KillLine);
        typed(&mut e, "/resume 2");
        assert_eq!(
            e.key(Key::Enter { more: false }),
            Outcome::Submit("/resume 2".into())
        );
    }

    #[test]
    fn a_note_shows_with_no_choices_and_arrows_then_keep_the_history() {
        let mut e = Editor {
            commands: vec![picker("/model", &[], Some("listing models ..."))],
            ..Editor::default()
        };
        typed(&mut e, "earlier");
        e.key(Key::Enter { more: false });
        typed(&mut e, "/model");
        // Opens to show the note.
        assert_eq!(e.key(Key::Enter { more: false }), Outcome::Edited);
        let m = e.menu().unwrap();
        assert!(m.items.is_empty());
        assert_eq!(m.note.as_deref(), Some("listing models ..."));
        // No choice to move to: Up walks the history, Tab inserts nothing
        // it should not.
        e.key(Key::Up);
        assert_eq!(e.text(), "earlier");
        // A picker with nothing and no note runs bare, as before.
        let mut e = Editor {
            commands: vec![picker("/resume", &[], None)],
            ..Editor::default()
        };
        typed(&mut e, "/resume");
        assert_eq!(
            e.key(Key::Enter { more: false }),
            Outcome::Submit("/resume".into())
        );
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
    fn a_pool_wider_than_the_menu_still_walks_it_whole() {
        let mut e = Editor::default();
        let args = (0..12).map(|i| format!("m{i}")).collect::<Vec<_>>();
        e.commands = vec![Command::with_words("/model", args)];
        typed(&mut e, "/model m");
        // The menu holds the whole pool; the rows drawn are a window.
        assert_eq!(e.menu().map(|m| m.items.len()), Some(12));
        // The first Down picks the first row, as with every pool.
        e.key(Key::Down);
        assert_eq!(e.menu().unwrap().selected, Some(0));
        // Picking one deep in the pool is not cut by what is drawn.
        for _ in 0..9 {
            e.key(Key::Down);
        }
        e.key(Key::Tab);
        assert_eq!(e.text(), "/model m9");
        // An argument takes no trailing space; typing again rebuilds the
        // pool, whole.
        e.key(Key::Backspace);
        assert_eq!(e.menu().map(|m| m.items.len()), Some(12));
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
    fn layout_indents_every_row_after_the_first_by_the_same_two_columns() {
        let at_end = |s: &str, w| {
            let t: Vec<char> = s.chars().collect();
            layout(&t, t.len(), w)
        };
        // Wrapped rows and rows after a newline start in the same column.
        let f = at_end("abcdefgh\nxy", 6);
        assert_eq!(f.rows, ["› abcd", "  efgh", "  xy"]);
        assert_eq!(f.cursor, (2, 4));
        let t: Vec<char> = "abcdefgh\nxy".chars().collect();
        assert_eq!(layout(&t, 4, 6).cursor, (1, 2));
        // A full last row puts the cursor on a new one, indented.
        let f = at_end("abcd", 6);
        assert_eq!(f.rows, ["› abcd", "  "]);
        assert_eq!(f.cursor, (1, 2));
        // Wide characters take two columns and never split.
        let f = at_end("ab日本", 7);
        assert_eq!(f.rows, ["› ab日", "  本"]);
        assert_eq!(f.cursor, (1, 4));
        assert_eq!(at_end("\tx", 20).rows, ["›     x"]);
    }

    #[test]
    fn layout_wraps_at_spaces_and_breaks_only_a_word_longer_than_a_row() {
        let t: Vec<char> = "ab cdef".chars().collect();
        // The word being typed moves down whole; the cursor goes with it.
        let f = layout(&t, t.len(), 7);
        assert_eq!(f.rows, ["› ab ", "  cdef"]);
        assert_eq!(f.cursor, (1, 6));
        assert_eq!(layout(&t, 3, 7).cursor, (1, 2));
        assert_eq!(layout(&t, 1, 7).cursor, (0, 3));
        // A space that ends a full row is not drawn; the cursor on it
        // starts the next row.
        let t: Vec<char> = "abcd efg".chars().collect();
        let f = layout(&t, 4, 6);
        assert_eq!(f.rows, ["› abcd", "  efg"]);
        assert_eq!(f.cursor, (1, 2));
        // A word that no longer fits moves down; one wider than a whole row
        // then breaks where that row ends.
        let t: Vec<char> = "x abcdefghij".chars().collect();
        assert_eq!(layout(&t, t.len(), 8).rows, ["› x ", "  abcdef", "  ghij"]);
    }
}
