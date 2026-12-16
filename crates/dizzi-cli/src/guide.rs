//! The guided provider setup (docs/agent-loop.md, "Setting up a
//! provider"): one question at a time, in the scrollback, with the same `›`
//! menus the prompt draws. It opens on a first run with nothing set up,
//! and again with `/providers` or `dizzi providers`.
//!
//! Pure: `guide_term.rs` reads the keys, runs the checks, saves, and draws
//! what `lines` returns. Keys go in through `key`, and what to do comes
//! back as an `Effect`; the outcome of a check comes back in `checked`.

use dizzi_loop::api::{Effort, Pricing, Usage};
use dizzi_loop::setup::{self, Configured, KeyNeed, Removal, Target, HOSTS};

use crate::focus::{Line, Style};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
    Up,
    Down,
    Left,
    Right,
    Enter,
    Esc,
    Backspace,
    /// Ctrl-U: clear what is typed.
    Clear,
    Char(char),
    Paste(String),
    /// Ctrl-C: leave the guide.
    Interrupt,
}

/// What a provider's live check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    Models(usize),
    Failed(String),
    /// Not set up, so not checked.
    NotSetUp,
}

/// A provider as the list `/providers` opens with shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub c: Configured,
    pub check: Check,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// Nothing is set up, and dizzi waits on a model.
    FirstRun,
    /// `/providers` in a session (`session`), or `dizzi providers`.
    Manage { session: bool },
}

/// What the guide is told when it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Context {
    /// How dizzi's home is shown: `~/.dizzi`.
    pub home: String,
    pub anthropic_url: String,
    /// `ANTHROPIC_API_KEY` is set, and wins over a saved key.
    pub anthropic_env: bool,
    /// The provider and model in use (or to start on), if any.
    pub current: Option<(String, String)>,
    pub effort: Effort,
}

/// A provider that checked out and was saved: what the guide shows next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ready {
    /// The settled line's label and text: `key` and "works · saved to
    /// ...", or `server` and "localhost:11434 · 3 models".
    pub found: (String, String),
    /// Each model and its price, as shown.
    pub models: Vec<(String, String)>,
    /// The efforts the provider sends; none where it sends none.
    pub efforts: Vec<Effort>,
    /// Things the human should know before starting.
    pub notes: Vec<String>,
}

/// The model the human picked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picked {
    /// `provider:model`, as `/model` takes it.
    pub model: String,
    /// None where the provider sends no effort.
    pub effort: Option<Effort>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    None,
    /// List `target`'s models with `key`; on success save it (the key, and
    /// the table for a host) and answer with `checked`.
    Check {
        target: Target,
        key: Option<String>,
    },
    /// Delete what `removal` names for `name`, and answer with `removed`.
    Remove {
        name: String,
        removal: Removal,
    },
    /// Check every provider again and answer with `set_rows`.
    Recheck,
    /// The guide is over: a model picked, or none.
    Done(Option<Picked>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Home,
    Pick,
    Host,
    Name,
    Url,
    Key,
    Checking,
    Retry,
    Model,
    Remove,
    Confirm,
}

/// What Enter does on the list `/providers` opens with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HomeItem {
    Add,
    Fix(usize),
    Remove,
    Leave,
}

/// A row of the model menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelItem {
    Model(usize),
    Keep,
}

/// Model rows shown at once; the rest scroll, and typing filters them.
pub const WINDOW: usize = 8;

const PICK: [(&str, &str); 5] = [
    ("Anthropic", "Claude · API key · billed per token"),
    ("OpenAI", "GPT · API key · billed per token"),
    (
        "ChatGPT plan",
        "GPT · sign in with ChatGPT · uses your ChatGPT plan, not per token",
    ),
    (
        "Ollama",
        "models on this machine · free · no key · :cloud ones are billed",
    ),
    (
        "Another host",
        "OpenRouter, Groq, Together, LM Studio, any OpenAI-compatible API",
    ),
];

pub struct Guide {
    mode: Mode,
    cx: Context,
    step: Step,
    rows: Vec<Row>,
    /// The menu's cursor on this step.
    at: usize,
    /// What is typed: a host's name, its URL, or a key.
    text: String,
    /// The host name typed, while its URL is asked.
    name: String,
    target: Option<Target>,
    /// Where Esc goes from the key, the check and the retry.
    back: (Step, usize),
    error: Option<String>,
    ready: Option<Ready>,
    filter: String,
    effort: Effort,
    /// Something saved since the list was checked.
    dirty: bool,
    /// The row being removed.
    removing: Option<usize>,
    /// A note under the list: what was just removed.
    note: Option<Line>,
    /// Shown at the bottom while the driver works: "checking providers".
    pub busy: Option<String>,
}

impl Guide {
    pub fn new(mode: Mode, cx: Context, rows: Vec<Row>) -> Guide {
        let step = match mode {
            Mode::FirstRun => Step::Pick,
            Mode::Manage { .. } => Step::Home,
        };
        Guide {
            effort: cx.effort,
            mode,
            cx,
            step,
            rows,
            at: 0,
            text: String::new(),
            name: String::new(),
            target: None,
            back: (Step::Pick, 0),
            error: None,
            ready: None,
            filter: String::new(),
            dirty: false,
            removing: None,
            note: None,
            busy: None,
        }
    }

    pub fn checking(&self) -> bool {
        self.step == Step::Checking
    }

    fn manage(&self) -> bool {
        matches!(self.mode, Mode::Manage { .. })
    }

    fn in_use(&self) -> Option<&str> {
        self.cx.current.as_ref().map(|(p, _)| p.as_str())
    }

    fn go(&mut self, step: Step, at: usize) {
        self.step = step;
        self.at = at;
        self.error = None;
        self.text.clear();
    }

    fn go_home(&mut self) -> Effect {
        self.go(Step::Home, 0);
        self.target = None;
        if std::mem::take(&mut self.dirty) {
            Effect::Recheck
        } else {
            Effect::None
        }
    }

    fn home_items(&self) -> Vec<HomeItem> {
        let mut items = vec![HomeItem::Add];
        for (i, r) in self.rows.iter().enumerate() {
            if r.c.set_up && !r.c.env_key && matches!(r.check, Check::Failed(_)) {
                items.push(HomeItem::Fix(i));
            }
        }
        if !self.removable().is_empty() {
            items.push(HomeItem::Remove);
        }
        items.push(HomeItem::Leave);
        items
    }

    /// The rows that can be removed: not the one in use.
    fn removable(&self) -> Vec<usize> {
        (0..self.rows.len())
            .filter(|&i| {
                self.rows[i].c.removal.is_some()
                    && Some(self.rows[i].c.target.name.as_str()) != self.in_use()
            })
            .collect()
    }

    fn model_items(&self) -> Vec<ModelItem> {
        let mut items: Vec<ModelItem> = self
            .ready
            .iter()
            .flat_map(|r| r.models.iter().enumerate())
            .filter(|(_, (id, _))| id.contains(self.filter.as_str()))
            .map(|(i, _)| ModelItem::Model(i))
            .collect();
        if self.manage() && self.cx.current.is_some() {
            items.push(ModelItem::Keep);
        }
        items
    }

    fn menu_len(&self) -> usize {
        match self.step {
            Step::Home => self.home_items().len(),
            Step::Pick => PICK.len(),
            Step::Host => HOSTS.len() + 1,
            Step::Model => self.model_items().len(),
            Step::Remove => self.removable().len(),
            Step::Confirm => 2,
            _ => 0,
        }
    }

    fn move_by(&mut self, k: &Key) {
        let n = self.menu_len();
        if n == 0 {
            return;
        }
        self.at = match k {
            Key::Down => (self.at + 1) % n,
            _ => (self.at + n - 1) % n,
        };
    }

    /// Starts on `t`: the key if it takes one, else straight to the check.
    fn begin(&mut self, t: Target, back: (Step, usize)) -> Effect {
        // A sign-in has no key to type: the check opens the browser.
        let keyless = matches!(t.key, KeyNeed::None | KeyNeed::SignIn);
        self.target = Some(t);
        self.back = back;
        self.go(Step::Key, 0);
        if keyless {
            return self.check(None);
        }
        Effect::None
    }

    fn check(&mut self, key: Option<String>) -> Effect {
        let Some(target) = self.target.clone() else {
            return Effect::None;
        };
        self.step = Step::Checking;
        self.error = None;
        Effect::Check { target, key }
    }

    fn back(&mut self) -> Effect {
        let (step, at) = self.back;
        if step == Step::Home {
            return self.go_home();
        }
        if step == Step::Url {
            self.go(Step::Url, 0);
            self.text = self
                .target
                .as_ref()
                .map_or(String::new(), |t| t.base_url.clone());
            return Effect::None;
        }
        self.go(step, at);
        Effect::None
    }

    fn edit(&mut self, k: Key) {
        match k {
            Key::Char(c) if !c.is_control() => self.text.push(c),
            // A paste may end in a newline; a key never holds one.
            Key::Paste(s) => self.text.extend(s.chars().filter(|c| !c.is_control())),
            Key::Backspace => {
                self.text.pop();
            }
            Key::Clear => self.text.clear(),
            _ => {}
        }
    }

    pub fn key(&mut self, k: Key) -> Effect {
        if k == Key::Interrupt {
            return Effect::Done(None);
        }
        if matches!(k, Key::Up | Key::Down) && self.menu_len() > 0 {
            self.move_by(&k);
            return Effect::None;
        }
        match self.step {
            Step::Home => match k {
                Key::Esc => Effect::Done(None),
                Key::Enter => match self.home_items().get(self.at).copied() {
                    Some(HomeItem::Add) => {
                        self.note = None;
                        self.go(Step::Pick, 0);
                        Effect::None
                    }
                    Some(HomeItem::Fix(i)) => {
                        self.note = None;
                        let t = self.rows[i].c.target.clone();
                        self.begin(t, (Step::Home, 0))
                    }
                    Some(HomeItem::Remove) => {
                        self.note = None;
                        self.go(Step::Remove, 0);
                        Effect::None
                    }
                    Some(HomeItem::Leave) | None => Effect::Done(None),
                },
                _ => Effect::None,
            },
            Step::Pick => match k {
                Key::Esc if self.manage() => self.go_home(),
                Key::Esc => Effect::Done(None),
                Key::Enter => match self.at {
                    0 => self.begin(Target::anthropic(&self.cx.anthropic_url), (Step::Pick, 0)),
                    1 => self.begin(Target::openai(), (Step::Pick, 1)),
                    2 => self.begin(Target::chatgpt(), (Step::Pick, 2)),
                    3 => self.begin(Target::ollama(), (Step::Pick, 3)),
                    _ => {
                        self.go(Step::Host, 0);
                        Effect::None
                    }
                },
                _ => Effect::None,
            },
            Step::Host => match k {
                Key::Esc => {
                    self.go(Step::Pick, 3);
                    Effect::None
                }
                Key::Enter => match HOSTS.get(self.at) {
                    Some(p) => self.begin(p.target(), (Step::Host, self.at)),
                    None => {
                        self.go(Step::Name, 0);
                        Effect::None
                    }
                },
                _ => Effect::None,
            },
            Step::Name => match k {
                Key::Esc => {
                    self.go(Step::Host, HOSTS.len());
                    Effect::None
                }
                Key::Enter => {
                    match setup::check_name(&self.text) {
                        Ok(n) => {
                            self.name = n;
                            self.go(Step::Url, 0);
                        }
                        Err(e) => self.error = Some(format!("{e:#}")),
                    }
                    Effect::None
                }
                k => {
                    self.edit(k);
                    Effect::None
                }
            },
            Step::Url => match k {
                Key::Esc => {
                    let name = self.name.clone();
                    self.go(Step::Name, 0);
                    self.text = name;
                    Effect::None
                }
                Key::Enter => match setup::check_url(&self.text) {
                    Ok(u) => {
                        let t = Target::custom(&self.name, &u);
                        self.begin(t, (Step::Url, 0))
                    }
                    Err(e) => {
                        self.error = Some(format!("{e:#}"));
                        Effect::None
                    }
                },
                k => {
                    self.edit(k);
                    Effect::None
                }
            },
            Step::Key => match k {
                Key::Esc => self.back(),
                Key::Enter => {
                    let need = self.target.as_ref().map_or(KeyNeed::Required, |t| t.key);
                    if need == KeyNeed::Optional && self.text.trim().is_empty() {
                        return self.check(None);
                    }
                    match setup::check_key(&self.text) {
                        Ok(k) => {
                            self.text.clear();
                            self.check(Some(k))
                        }
                        Err(e) => {
                            self.error = Some(format!("{e:#}"));
                            Effect::None
                        }
                    }
                }
                k => {
                    self.edit(k);
                    self.error = None;
                    Effect::None
                }
            },
            Step::Checking => match k {
                // The driver drops the check's answer once the step moves.
                Key::Esc => {
                    let keyless = self.target.as_ref().is_some_and(|t| t.key == KeyNeed::None);
                    if keyless {
                        return self.back();
                    }
                    self.step = Step::Key;
                    self.error = Some("stopped checking; nothing was saved".into());
                    Effect::None
                }
                _ => Effect::None,
            },
            Step::Retry => match k {
                Key::Esc => self.back(),
                Key::Enter => self.check(None),
                _ => Effect::None,
            },
            Step::Model => match k {
                Key::Esc if self.manage() => self.go_home(),
                Key::Esc => {
                    self.ready = None;
                    self.target = None;
                    self.go(Step::Pick, 0);
                    Effect::None
                }
                Key::Left | Key::Right => {
                    let efforts = self.ready.as_ref().map_or(&[][..], |r| &r.efforts[..]);
                    if let Some(i) = efforts.iter().position(|e| *e == self.effort) {
                        let j = match k {
                            Key::Left => i.saturating_sub(1),
                            _ => (i + 1).min(efforts.len() - 1),
                        };
                        self.effort = efforts[j];
                    }
                    Effect::None
                }
                Key::Char(c) if !c.is_control() => {
                    self.filter.push(c);
                    self.at = 0;
                    Effect::None
                }
                Key::Backspace => {
                    self.filter.pop();
                    self.at = 0;
                    Effect::None
                }
                Key::Clear => {
                    self.filter.clear();
                    self.at = 0;
                    Effect::None
                }
                Key::Enter => match self.model_items().get(self.at).copied() {
                    Some(ModelItem::Model(i)) => {
                        let (Some(t), Some(r)) = (&self.target, &self.ready) else {
                            return Effect::None;
                        };
                        Effect::Done(Some(Picked {
                            model: format!("{}:{}", t.name, r.models[i].0),
                            effort: (!r.efforts.is_empty()).then_some(self.effort),
                        }))
                    }
                    Some(ModelItem::Keep) => self.go_home(),
                    None => Effect::None,
                },
                _ => Effect::None,
            },
            Step::Remove => match k {
                Key::Esc => self.go_home(),
                Key::Enter => {
                    if let Some(&i) = self.removable().get(self.at) {
                        self.removing = Some(i);
                        self.go(Step::Confirm, 0);
                    }
                    Effect::None
                }
                _ => Effect::None,
            },
            Step::Confirm => match k {
                Key::Esc => {
                    self.go(Step::Remove, 0);
                    Effect::None
                }
                Key::Enter if self.at == 1 => {
                    let Some(r) = self.removing.and_then(|i| self.rows.get(i)) else {
                        return self.go_home();
                    };
                    match r.c.removal {
                        Some(removal) => Effect::Remove {
                            name: r.c.target.name.clone(),
                            removal,
                        },
                        None => self.go_home(),
                    }
                }
                Key::Enter => {
                    self.go(Step::Remove, 0);
                    Effect::None
                }
                _ => Effect::None,
            },
        }
    }

    /// The check's outcome. One that comes back after the human stopped it
    /// is dropped.
    pub fn checked(&mut self, r: Result<Ready, String>) {
        if self.step != Step::Checking {
            return;
        }
        match r {
            Ok(ready) => {
                self.dirty = true;
                self.filter.clear();
                let ids: Vec<String> = ready.models.iter().map(|(id, _)| id.clone()).collect();
                let current = match (&self.cx.current, &self.target) {
                    (Some((p, m)), Some(t)) if *p == t.name => Some(m.as_str()),
                    _ => None,
                };
                self.at = setup::preferred(&ids, current);
                if !ready.efforts.contains(&self.effort) {
                    self.effort = if ready.efforts.contains(&Effort::High) {
                        Effort::High
                    } else {
                        ready.efforts.last().copied().unwrap_or(self.effort)
                    };
                }
                self.ready = Some(ready);
                self.step = Step::Model;
            }
            Err(e) => {
                self.error = Some(e);
                let keyless = self.target.as_ref().is_some_and(|t| t.key == KeyNeed::None);
                self.step = if keyless { Step::Retry } else { Step::Key };
            }
        }
    }

    /// The removal's outcome: on success the list is checked again.
    pub fn removed(&mut self, r: Result<(), String>) -> Effect {
        let name = self
            .removing
            .take()
            .and_then(|i| self.rows.get(i))
            .map_or(String::new(), |r| r.c.target.name.clone());
        self.go(Step::Home, 0);
        match r {
            Ok(()) => {
                self.note = Some(
                    Line::new()
                        .push(Style::Green, "    ✓ ")
                        .push(Style::Dim, format!("removed {name}")),
                );
                Effect::Recheck
            }
            Err(e) => {
                self.note = Some(
                    Line::new()
                        .push(Style::Red, "    ✗ ")
                        .push(Style::Red, format!("could not remove {name}: {e}")),
                );
                Effect::None
            }
        }
    }

    pub fn set_rows(&mut self, rows: Vec<Row>) {
        self.rows = rows;
        self.at = self.at.min(self.menu_len().saturating_sub(1));
    }

    /// The lines to draw and where the cursor goes in them (row, column),
    /// for a step that takes typing.
    pub fn lines(&self, width: usize) -> (Vec<Line>, Option<(usize, usize)>) {
        let mut out: Vec<Line> = Vec::new();
        let mut cursor = None;
        if self.manage() {
            // A blank line under the prompt's sent `/providers`; part of the
            // frame, so it goes when the guide does.
            out.push(Line::new());
        }
        if self.mode == Mode::FirstRun {
            out.push(Line::new().push(
                Style::Plain,
                "dizzi needs a model to talk to. Pick a provider and it takes about a minute.",
            ));
            out.push(Line::new().push(
                Style::Faint,
                "You can come back here any time with /providers.",
            ));
            out.push(Line::new());
        }
        if matches!(self.step, Step::Home | Step::Remove | Step::Confirm) {
            self.list(&mut out);
        }
        self.settled(&mut out);
        match self.step {
            Step::Home => {
                let leave = match self.mode {
                    Mode::Manage { session: true } => "Back to the session",
                    _ => "Done",
                };
                let items: Vec<(String, String)> = self
                    .home_items()
                    .iter()
                    .map(|i| match i {
                        HomeItem::Add => ("Add a provider".into(), String::new()),
                        HomeItem::Fix(r) => (
                            format!("Fix {}", self.rows[*r].c.target.name),
                            String::new(),
                        ),
                        HomeItem::Remove => ("Remove a provider".into(), String::new()),
                        HomeItem::Leave => (leave.into(), String::new()),
                    })
                    .collect();
                menu(&mut out, &items, self.at, 0);
                hint(&mut out, "↑↓ select · enter picks · esc leaves");
            }
            Step::Pick => {
                heading(&mut out, "Which provider?");
                let items: Vec<(String, String)> = PICK
                    .iter()
                    .map(|(l, d)| (l.to_string(), d.to_string()))
                    .collect();
                menu(&mut out, &items, self.at, 16);
                hint(
                    &mut out,
                    if self.manage() {
                        "↑↓ select · enter picks · esc goes back"
                    } else {
                        "↑↓ select · enter picks · esc quits"
                    },
                );
            }
            Step::Host => {
                heading(&mut out, "Which host?");
                let mut items: Vec<(String, String)> = HOSTS
                    .iter()
                    .map(|p| {
                        let mut d = bare(p.base_url);
                        if p.local {
                            d.push_str(" · free · no key");
                        }
                        (p.label.to_string(), d)
                    })
                    .collect();
                items.push(("Custom".into(), "any OpenAI-compatible /v1 URL".into()));
                menu(&mut out, &items, self.at, 14);
                let writes = match HOSTS.get(self.at) {
                    Some(p) if p.local => {
                        format!("writes [{}] to {}/providers.toml", p.name, self.cx.home)
                    }
                    Some(p) => format!(
                        "writes [{}] to {}/providers.toml and its key to {}/{}-key",
                        p.name, self.cx.home, self.cx.home, p.name
                    ),
                    None => format!(
                        "writes [name] to {}/providers.toml, and a key if it takes one",
                        self.cx.home
                    ),
                };
                out.push(Line::new().push(Style::Faint, format!("    {writes}")));
                hint(&mut out, "↑↓ select · enter picks · esc goes back");
            }
            Step::Name => {
                heading(&mut out, "Name this host");
                out.push(Line::new().push(
                    Style::Faint,
                    "  lowercase letters, digits and -; its models are then name:model",
                ));
                out.push(Line::new());
                cursor = Some(input(&mut out, "name", &self.text));
                self.error_line(&mut out, width);
                hint(&mut out, "enter goes on · esc goes back");
            }
            Step::Url => {
                heading(&mut out, format!("Where is {}?", self.name));
                out.push(Line::new().push(
                    Style::Faint,
                    "  its OpenAI-compatible base URL, usually ending in /v1, e.g. http://localhost:8000/v1",
                ));
                out.push(Line::new());
                cursor = Some(input(&mut out, "url", &self.text));
                self.error_line(&mut out, width);
                hint(&mut out, "enter checks it · esc goes back");
            }
            Step::Key => {
                let Some(t) = &self.target else {
                    return (out, None);
                };
                let optional = t.key == KeyNeed::Optional;
                heading(
                    &mut out,
                    if optional {
                        format!(
                            "Paste {}'s API key, or press enter if it takes none",
                            t.label
                        )
                    } else {
                        format!("Paste your {} API key", t.label)
                    },
                );
                let page = t
                    .key_page
                    .map_or(String::new(), |p| format!("Make one at {p}. "));
                out.push(Line::new().push(
                    Style::Faint,
                    format!("  {page}It stays hidden as you type."),
                ));
                if t.name == setup::ANTHROPIC && self.cx.anthropic_env {
                    out.push(Line::new().push(
                        Style::Yellow,
                        "  ! ANTHROPIC_API_KEY is set in this shell, and wins over a saved key",
                    ));
                }
                out.push(Line::new());
                let n = self.text.chars().count();
                let dots: String = "•".repeat(n.min(48));
                let shown = if n > 48 {
                    format!("{dots} ({n})")
                } else {
                    dots
                };
                let row = out.len();
                let l = Line::new()
                    .push(Style::Accent, "  key › ")
                    .push(Style::Plain, shown);
                cursor = Some((row, l.width()));
                out.push(l);
                if self.error.is_some() {
                    self.error_line(&mut out, width);
                    out.push(Line::new().push(
                        Style::Faint,
                        "    nothing was saved; paste it again, or esc to go back",
                    ));
                }
                hint(&mut out, "enter checks it · esc goes back");
            }
            Step::Checking => {
                if let Some(t) = &self.target {
                    let what = if t.key == KeyNeed::None {
                        format!("looking for {} at {} ...", t.label, t.host())
                    } else {
                        format!("checking with {} ...", t.host())
                    };
                    out.push(
                        Line::new()
                            .push(Style::Accent, "  [o_o] ")
                            .push(Style::Dim, what),
                    );
                }
                hint(&mut out, "esc stops");
            }
            Step::Retry => {
                self.error_line(&mut out, width);
                if let Some(h) = self.target.as_ref().and_then(setup::start_hint) {
                    out.push(Line::new().push(Style::Faint, format!("    {h}")));
                }
                hint(&mut out, "enter looks again · esc goes back");
            }
            Step::Model => self.model_lines(&mut out, width),
            Step::Remove => {
                heading(&mut out, "Remove which provider?");
                let items: Vec<(String, String)> = self
                    .removable()
                    .iter()
                    .map(|&i| {
                        let c = &self.rows[i].c;
                        (c.target.name.clone(), self.deletes(c))
                    })
                    .collect();
                menu(&mut out, &items, self.at, 14);
                if let Some(p) = self.in_use() {
                    if self
                        .rows
                        .iter()
                        .any(|r| r.c.target.name == p && r.c.removal.is_some())
                    {
                        out.push(Line::new().push(
                            Style::Faint,
                            format!("    {p} is in use; /model another before removing it"),
                        ));
                    }
                }
                hint(&mut out, "↑↓ select · enter picks · esc goes back");
            }
            Step::Confirm => {
                if let Some(r) = self.removing.and_then(|i| self.rows.get(i)) {
                    heading(&mut out, format!("Remove {}?", r.c.target.name));
                    out.push(
                        Line::new().push(Style::Faint, format!("  This {}.", self.deletes(&r.c))),
                    );
                }
                let items = [
                    ("Keep it".to_string(), String::new()),
                    ("Remove it".to_string(), String::new()),
                ];
                menu(&mut out, &items, self.at, 0);
                hint(&mut out, "↑↓ select · enter picks · esc goes back");
            }
        }
        if let Some(b) = &self.busy {
            out.push(
                Line::new()
                    .push(Style::Accent, "  [o_o] ")
                    .push(Style::Dim, b.clone()),
            );
        }
        (out, cursor)
    }

    /// What removing `c` deletes, as a phrase.
    fn deletes(&self, c: &Configured) -> String {
        let name = &c.target.name;
        let mut parts = Vec::new();
        if c.removal.is_some_and(|r| r.table) {
            parts.push(format!("[{name}] in {}/providers.toml", self.cx.home));
        }
        if c.removal.is_some_and(|r| r.key_file) {
            parts.push(format!("{}/{name}-key", self.cx.home));
        }
        format!("deletes {}", parts.join(" and "))
    }

    fn error_line(&self, out: &mut Vec<Line>, width: usize) {
        if let Some(e) = &self.error {
            para(out, (Style::Red, "  ✗ "), Style::Red, e, width);
        }
    }

    /// The list `/providers` opens with.
    fn list(&self, out: &mut Vec<Line>) {
        heading(out, "Providers");
        let width = self
            .rows
            .iter()
            .map(|r| r.c.target.name.chars().count())
            .max()
            .unwrap_or(0)
            + 3;
        for r in &self.rows {
            let name = format!("{:<width$}", r.c.target.name);
            let in_use = Some(r.c.target.name.as_str()) == self.in_use();
            let mut l = match (&r.check, r.c.set_up) {
                (Check::Models(n), _) => Line::new()
                    .push(Style::Green, "    ✓ ")
                    .push(Style::Plain, name)
                    .push(Style::Dim, format!("{} · {}", r.c.source, models(*n))),
                (Check::Failed(e), true) => {
                    let mut e = e.clone();
                    if r.c.env_key {
                        e.push_str(" (fix ANTHROPIC_API_KEY in your shell)");
                    }
                    Line::new()
                        .push(Style::Red, "    ✗ ")
                        .push(Style::Plain, name)
                        .push(Style::Red, e)
                }
                // Ollama, built in but not set up, that did not answer.
                (Check::Failed(_), false) => Line::new()
                    .push(Style::Faint, "    - ")
                    .push(Style::Faint, name)
                    .push(Style::Faint, format!("not running at {}", r.c.source)),
                (Check::NotSetUp, _) => Line::new()
                    .push(Style::Faint, "    - ")
                    .push(Style::Faint, name)
                    .push(Style::Faint, "not set up"),
            };
            if in_use {
                l = l.push(Style::Accent, "  in use");
            }
            out.push(l);
        }
        if let Some(n) = &self.note {
            out.push(n.clone());
        }
        out.push(Line::new());
    }

    /// The answers so far, each on a `✓` line.
    fn settled(&self, out: &mut Vec<Line>) {
        let done = |label: &str, text: String| {
            Line::new()
                .push(Style::Green, "  ✓ ")
                .push(Style::Dim, format!("{label:<10}"))
                .push(Style::Plain, text)
        };
        match self.step {
            Step::Name | Step::Url => {
                out.push(done("provider", "Another host".into()));
                if self.step == Step::Url {
                    out.push(done("name", self.name.clone()));
                }
                out.push(Line::new());
            }
            Step::Key | Step::Checking | Step::Retry | Step::Model => {
                if let Some(t) = &self.target {
                    out.push(done("provider", t.label.clone()));
                }
                if let (Step::Model, Some(r)) = (self.step, &self.ready) {
                    out.push(done(&r.found.0, r.found.1.clone()));
                }
                out.push(Line::new());
            }
            _ => {}
        }
    }

    fn model_lines(&self, out: &mut Vec<Line>, width: usize) {
        let Some(r) = &self.ready else { return };
        heading(
            out,
            match self.mode {
                Mode::Manage { session: true } => "Switch to which model?",
                Mode::Manage { session: false } => "Start new sessions on which model?",
                Mode::FirstRun => "Start with which model?",
            },
        );
        let items = self.model_items();
        let col = r
            .models
            .iter()
            .map(|(id, _)| id.chars().count())
            .max()
            .unwrap_or(0)
            + 3;
        if !self.filter.is_empty() || r.models.len() > WINDOW {
            out.push(
                Line::new()
                    .push(Style::Faint, "  filter › ")
                    .push(Style::Plain, self.filter.clone()),
            );
        }
        let models: Vec<usize> = items
            .iter()
            .filter_map(|i| match i {
                ModelItem::Model(m) => Some(*m),
                ModelItem::Keep => None,
            })
            .collect();
        let start = if self.at < models.len() {
            self.at.saturating_sub(WINDOW - 1)
        } else {
            models.len().saturating_sub(WINDOW)
        };
        if models.is_empty() {
            out.push(Line::new().push(
                Style::Faint,
                format!("    no model has {:?} in its name", self.filter),
            ));
        }
        for (k, &m) in models.iter().enumerate().skip(start).take(WINDOW) {
            let (id, price) = &r.models[m];
            let label = format!("{id:<col$}");
            out.push(if k == self.at {
                Line::new()
                    .push(Style::Accent, format!("  › {label}"))
                    .push(Style::Dim, price.clone())
            } else {
                Line::new()
                    .push(Style::Dim, format!("    {label}"))
                    .push(Style::Faint, price.clone())
            });
        }
        let more = models.len().saturating_sub(start + WINDOW);
        if more > 0 {
            out.push(Line::new().push(Style::Faint, format!("    … {more} more · type to filter")));
        }
        if items.last() == Some(&ModelItem::Keep) {
            let current = self.cx.current.as_ref().map_or(String::new(), |(p, m)| {
                if p == setup::ANTHROPIC {
                    m.clone()
                } else {
                    format!("{p}:{m}")
                }
            });
            let label = format!("keep {current}");
            out.push(if self.at == items.len() - 1 {
                Line::new().push(Style::Accent, format!("  › {label}"))
            } else {
                Line::new().push(Style::Dim, format!("    {label}"))
            });
        }
        if !r.efforts.is_empty() {
            out.push(Line::new());
            let mut l = Line::new().push(Style::Heading, "  effort ");
            for e in &r.efforts {
                l = if *e == self.effort {
                    l.push(Style::Accent, format!(" [{e}]"))
                } else {
                    l.push(Style::Faint, format!("  {e} "))
                };
            }
            out.push(l);
        }
        if r.efforts.is_empty() && !r.notes.is_empty() {
            out.push(Line::new());
        }
        for n in &r.notes {
            para(out, (Style::Yellow, "  ! "), Style::Yellow, n, width);
        }
        let enter = match self.mode {
            Mode::Manage { session: true } => "enter switches",
            _ => "enter starts",
        };
        let effort = if r.efforts.is_empty() {
            ""
        } else {
            " · ←→ effort"
        };
        hint(
            out,
            &format!("↑↓ model{effort} · type to filter · {enter} · esc goes back"),
        );
    }

    /// What stays in the scrollback once the guide is over: the answers,
    /// and the model picked. Nothing when none was picked.
    pub fn closing(&self, picked: Option<&Picked>) -> Vec<Line> {
        let Some(p) = picked else { return Vec::new() };
        let mut out = Vec::new();
        self.settled(&mut out);
        out.retain(|l| l.width() > 0);
        if self.manage() {
            out.insert(0, Line::new());
        }
        let effort = p.effort.map_or(String::new(), |e| format!(" · {e}"));
        out.push(
            Line::new()
                .push(Style::Green, "  ✓ ")
                .push(Style::Dim, format!("{:<10}", "model"))
                .push(Style::Plain, format!("{}{effort}", p.model)),
        );
        out
    }
}

pub(crate) fn heading(out: &mut Vec<Line>, text: impl Into<String>) {
    out.push(
        Line::new()
            .push(Style::Plain, "  ")
            .push(Style::Heading, text),
    );
}

pub(crate) fn hint(out: &mut Vec<Line>, text: &str) {
    out.push(Line::new().push(Style::Faint, format!("    {text}")));
}

/// `text` after `marker`, wrapped at spaces to `width` columns, each
/// further row indented under the text's start. A word wider than a row is
/// left to the frame to cut.
pub(crate) fn para(
    out: &mut Vec<Line>,
    marker: (Style, &str),
    style: Style,
    text: &str,
    width: usize,
) {
    use unicode_width::UnicodeWidthStr;
    let lead = marker.1.width();
    let room = width.saturating_sub(lead).max(20);
    let mut rows: Vec<String> = vec![String::new()];
    for word in text.split_whitespace() {
        let row = rows.last_mut().expect("a row");
        if !row.is_empty() && row.width() + 1 + word.width() > room {
            rows.push(word.to_string());
        } else {
            if !row.is_empty() {
                row.push(' ');
            }
            row.push_str(word);
        }
    }
    for (i, r) in rows.into_iter().enumerate() {
        let l = if i == 0 {
            Line::new().push(marker.0, marker.1)
        } else {
            Line::new().push(Style::Plain, " ".repeat(lead))
        };
        out.push(l.push(style, r));
    }
}

/// A menu: the picked row marked and bright, the rest dim; each label
/// padded to `pad` columns before its description.
pub(crate) fn menu(out: &mut Vec<Line>, items: &[(String, String)], at: usize, pad: usize) {
    for (i, (label, desc)) in items.iter().enumerate() {
        let label = format!("{label:<pad$}");
        out.push(if i == at {
            Line::new()
                .push(Style::Accent, format!("  › {label} "))
                .push(Style::Dim, desc.clone())
        } else {
            Line::new()
                .push(Style::Dim, format!("    {label} "))
                .push(Style::Faint, desc.clone())
        });
    }
}

/// A line to type on; returns where its cursor goes.
pub(crate) fn input(out: &mut Vec<Line>, label: &str, text: &str) -> (usize, usize) {
    let l = Line::new()
        .push(Style::Accent, format!("  {label} › "))
        .push(Style::Plain, text.to_string());
    let at = (out.len(), l.width());
    out.push(l);
    at
}

/// A URL without its scheme.
fn bare(url: &str) -> String {
    url.split_once("://").map_or(url, |(_, r)| r).to_string()
}

fn models(n: usize) -> String {
    if n == 1 {
        "1 model".into()
    } else {
        format!("{n} models")
    }
}

/// A model's price as the menu shows it.
pub fn price_label(p: &Pricing) -> String {
    let per_million = |input: f64, output: f64| {
        let d = |x: f64| {
            if x.fract() == 0.0 {
                format!("${x:.0}")
            } else {
                format!("${x:.2}")
            }
        };
        format!("{} in · {} out per M tokens", d(input), d(output))
    };
    match p {
        Pricing::Free => "free".into(),
        Pricing::Plan => "ChatGPT plan".into(),
        Pricing::Unknown => "price unknown".into(),
        Pricing::PerMillion(p) => per_million(p.input, p.output),
        Pricing::Anthropic(m) => {
            let tokens = |input, output| Usage {
                input,
                output,
                ..Usage::default()
            };
            match (
                tokens(1_000_000, 0).dollars(m),
                tokens(0, 1_000_000).dollars(m),
            ) {
                (Some(i), Some(o)) => per_million(i, o),
                _ => "price unknown".into(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dizzi_loop::api::Price;
    use dizzi_loop::setup::ANTHROPIC_URL;

    fn cx() -> Context {
        Context {
            home: "~/.dizzi".into(),
            anthropic_url: ANTHROPIC_URL.into(),
            anthropic_env: false,
            current: None,
            effort: Effort::High,
        }
    }

    fn text(g: &Guide) -> String {
        g.lines(100)
            .0
            .iter()
            .map(|l| l.render(None))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn typed(g: &mut Guide, s: &str) {
        for c in s.chars() {
            g.key(Key::Char(c));
        }
    }

    fn ready(models: &[&str], efforts: &[Effort]) -> Ready {
        Ready {
            found: (
                "key".into(),
                "works · saved to ~/.dizzi/anthropic-key".into(),
            ),
            models: models
                .iter()
                .map(|m| (m.to_string(), "free".to_string()))
                .collect(),
            efforts: efforts.to_vec(),
            notes: Vec::new(),
        }
    }

    #[test]
    fn a_first_run_picks_anthropic_checks_the_key_and_starts_on_a_model() {
        let mut g = Guide::new(Mode::FirstRun, cx(), Vec::new());
        let t = text(&g);
        assert!(t.contains("dizzi needs a model to talk to"), "{t}");
        assert!(t.contains("› Anthropic"), "{t}");
        assert!(t.contains("/providers"), "{t}");
        assert_eq!(g.key(Key::Enter), Effect::None);
        let t = text(&g);
        assert!(t.contains("✓ provider  Anthropic"), "{t}");
        assert!(t.contains("platform.claude.com/settings/keys"), "{t}");
        // An empty key is refused before any request.
        assert_eq!(g.key(Key::Enter), Effect::None);
        assert!(text(&g).contains("the key is empty"));
        let key = format!("k{}", "-test-123");
        g.key(Key::Paste(format!("{key}\n")));
        let (lines, cursor) = g.lines(100);
        let shown = lines
            .iter()
            .map(|l| l.render(None))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!shown.contains(&key), "the key never shows: {shown}");
        assert!(shown.contains(&"•".repeat(key.len())), "{shown}");
        let (row, col) = cursor.unwrap();
        assert_eq!(col, lines[row].width());
        let Effect::Check { target, key: sent } = g.key(Key::Enter) else {
            panic!("no check")
        };
        assert_eq!(
            (target.name.as_str(), sent.as_deref()),
            ("anthropic", Some(key.as_str()))
        );
        assert!(text(&g).contains("checking with api.anthropic.com"));
        g.checked(Ok(ready(
            &["claude-sonnet-5-5", "claude-opus-5-5"],
            &Effort::ALL,
        )));
        let t = text(&g);
        assert!(t.contains("✓ key       works · saved"), "{t}");
        // The cursor starts on dizzi's default model.
        assert!(t.contains("› claude-opus-5-5"), "{t}");
        assert!(t.contains("[high]"), "{t}");
        g.key(Key::Right);
        let Effect::Done(Some(p)) = g.key(Key::Enter) else {
            panic!("not done")
        };
        assert_eq!(
            p,
            Picked {
                model: "anthropic:claude-opus-5-5".into(),
                effort: Some(Effort::Xhigh)
            }
        );
        let closing: Vec<String> = g.closing(Some(&p)).iter().map(|l| l.render(None)).collect();
        assert_eq!(closing.len(), 3, "{closing:?}");
        assert!(closing[2].contains("anthropic:claude-opus-5-5 · xhigh"));
    }

    #[test]
    fn a_refused_key_goes_back_to_the_key_and_esc_on_the_first_menu_quits() {
        let mut g = Guide::new(Mode::FirstRun, cx(), Vec::new());
        g.key(Key::Down);
        g.key(Key::Enter);
        typed(&mut g, "abc");
        assert!(matches!(g.key(Key::Enter), Effect::Check { .. }));
        g.checked(Err("api.openai.com refused the key: 401 bad".into()));
        let t = text(&g);
        assert!(
            t.contains("✗ api.openai.com refused the key: 401 bad"),
            "{t}"
        );
        assert!(t.contains("nothing was saved"), "{t}");
        // Stopping a check drops its late answer.
        typed(&mut g, "def");
        g.key(Key::Enter);
        g.key(Key::Esc);
        assert!(text(&g).contains("stopped checking"));
        g.checked(Ok(ready(&["m"], &[])));
        assert!(!text(&g).contains("Start with which model"));
        g.key(Key::Esc);
        assert!(text(&g).contains("› OpenAI"));
        assert_eq!(g.key(Key::Esc), Effect::Done(None));
        assert_eq!(g.key(Key::Interrupt), Effect::Done(None));
    }

    #[test]
    fn the_chatgpt_plan_signs_in_without_asking_for_a_key() {
        let mut g = Guide::new(Mode::FirstRun, cx(), Vec::new());
        g.key(Key::Down);
        g.key(Key::Down);
        let Effect::Check { target, key } = g.key(Key::Enter) else {
            panic!("no check")
        };
        assert_eq!((target.name.as_str(), key), ("chatgpt", None));
        assert_eq!(target.key, KeyNeed::SignIn);
        g.checked(Ok(ready(&["gpt-x"], &[])));
        assert!(text(&g).contains("gpt-x"), "the plan's models are offered");
    }

    #[test]
    fn ollama_needs_no_key_and_a_server_that_is_down_is_looked_for_again() {
        let mut g = Guide::new(Mode::FirstRun, cx(), Vec::new());
        g.key(Key::Down);
        g.key(Key::Down);
        g.key(Key::Down);
        let Effect::Check { target, key } = g.key(Key::Enter) else {
            panic!("no check")
        };
        assert_eq!((target.name.as_str(), key), ("ollama", None));
        g.checked(Err("nothing answers at localhost:11434".into()));
        let t = text(&g);
        assert!(t.contains("ollama serve"), "{t}");
        assert!(matches!(g.key(Key::Enter), Effect::Check { .. }));
        g.checked(Ok(ready(&["qwen3:4b", "llama3.2:3b"], &[])));
        let t = text(&g);
        assert!(
            !t.contains("effort"),
            "no effort row where none is sent: {t}"
        );
        g.key(Key::Down);
        assert_eq!(
            g.key(Key::Enter),
            Effect::Done(Some(Picked {
                model: "ollama:llama3.2:3b".into(),
                effort: None
            }))
        );
    }

    #[test]
    fn a_custom_host_is_named_located_and_its_key_is_optional() {
        let mut g = Guide::new(Mode::FirstRun, cx(), Vec::new());
        g.key(Key::Up);
        g.key(Key::Enter);
        assert!(text(&g).contains("› OpenRouter"));
        for _ in 0..HOSTS.len() {
            g.key(Key::Down);
        }
        g.key(Key::Enter);
        typed(&mut g, "Bad Name");
        g.key(Key::Enter);
        assert!(text(&g).contains("is not a provider name"));
        g.key(Key::Clear);
        typed(&mut g, "vllm");
        g.key(Key::Enter);
        typed(&mut g, "localhost:8000");
        g.key(Key::Enter);
        assert!(text(&g).contains("not an http or https URL"));
        g.key(Key::Clear);
        typed(&mut g, "http://localhost:8000/v1/");
        assert_eq!(g.key(Key::Enter), Effect::None);
        assert!(text(&g).contains("or press enter if it takes none"));
        let Effect::Check { target, key } = g.key(Key::Enter) else {
            panic!("no check")
        };
        assert_eq!(key, None);
        assert_eq!(target.base_url, "http://localhost:8000/v1");
        assert_eq!(
            target.table.map(|t| t.base_url),
            Some("http://localhost:8000/v1".into())
        );
    }

    #[test]
    fn typing_filters_a_long_model_list_and_it_scrolls() {
        let mut g = Guide::new(Mode::FirstRun, cx(), Vec::new());
        g.key(Key::Down);
        g.key(Key::Enter);
        typed(&mut g, "k");
        g.key(Key::Enter);
        let names: Vec<String> = (0..20).map(|i| format!("model-{i:02}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        g.checked(Ok(ready(&refs, &[Effort::Low, Effort::High])));
        let t = text(&g);
        assert!(t.contains("… 12 more"), "{t}");
        for _ in 0..10 {
            g.key(Key::Down);
        }
        let t = text(&g);
        assert!(t.contains("› model-10") && !t.contains("model-00"), "{t}");
        typed(&mut g, "-1");
        let t = text(&g);
        assert!(t.contains("filter › -1") && t.contains("› model-10"), "{t}");
        assert!(!t.contains("model-02"), "{t}");
        typed(&mut g, "x");
        assert!(text(&g).contains("no model has"));
        assert_eq!(g.key(Key::Enter), Effect::None);
    }

    fn row(name: &str, set_up: bool, check: Check, removal: Option<Removal>) -> Row {
        let target = match name {
            "anthropic" => Target::anthropic(ANTHROPIC_URL),
            "openai" => Target::openai(),
            "ollama" => Target::ollama(),
            n => Target::custom(n, "https://h/v1"),
        };
        Row {
            c: Configured {
                source: if name == "ollama" {
                    "localhost:11434".into()
                } else {
                    format!("key ~/.dizzi/{name}-key")
                },
                target,
                set_up,
                env_key: false,
                removal,
            },
            check,
        }
    }

    fn both() -> Option<Removal> {
        Some(Removal {
            key_file: true,
            table: true,
        })
    }

    fn manage_cx() -> Context {
        Context {
            current: Some(("anthropic".into(), "claude-opus-5-5".into())),
            ..cx()
        }
    }

    #[test]
    fn providers_lists_each_checked_and_offers_to_fix_what_failed() {
        let rows = vec![
            row(
                "anthropic",
                true,
                Check::Models(3),
                Some(Removal {
                    key_file: true,
                    table: false,
                }),
            ),
            row("openai", false, Check::NotSetUp, None),
            row("ollama", false, Check::Failed("down".into()), None),
            row(
                "openrouter",
                true,
                Check::Failed("401: revoked".into()),
                both(),
            ),
        ];
        let mut g = Guide::new(Mode::Manage { session: true }, manage_cx(), rows);
        let t = text(&g);
        assert!(
            t.contains("✓ anthropic") && t.contains("3 models") && t.contains("in use"),
            "{t}"
        );
        assert!(t.contains("- openai") && t.contains("not set up"), "{t}");
        assert!(
            t.contains("- ollama") && t.contains("not running at localhost:11434"),
            "{t}"
        );
        assert!(
            t.contains("✗ openrouter") && t.contains("401: revoked"),
            "{t}"
        );
        assert!(t.contains("› Add a provider"), "{t}");
        assert!(
            t.contains("Fix openrouter") && t.contains("Back to the session"),
            "{t}"
        );
        g.key(Key::Down);
        g.key(Key::Enter);
        assert!(text(&g).contains("Paste openrouter's API key"));
        // Esc from a fix goes back to the list, nothing changed.
        assert_eq!(g.key(Key::Esc), Effect::None);
        assert!(text(&g).contains("Providers"));
        g.key(Key::Up);
        assert_eq!(g.key(Key::Enter), Effect::Done(None));
    }

    #[test]
    fn adding_mid_session_switches_or_keeps_and_a_change_rechecks_the_list() {
        let rows = vec![row("anthropic", true, Check::Models(3), None)];
        let mut g = Guide::new(Mode::Manage { session: true }, manage_cx(), rows);
        g.key(Key::Enter);
        g.key(Key::Down);
        g.key(Key::Down);
        assert!(matches!(g.key(Key::Enter), Effect::Check { .. }));
        g.checked(Ok(ready(&["qwen3:4b"], &[])));
        let t = text(&g);
        assert!(
            t.contains("Switch to which model?") && t.contains("keep claude-opus-5-5"),
            "{t}"
        );
        g.key(Key::Down);
        assert_eq!(g.key(Key::Enter), Effect::Recheck);
        assert!(text(&g).contains("Providers"));
        // Without a change, back to the list checks nothing.
        g.key(Key::Enter);
        assert_eq!(g.key(Key::Esc), Effect::None);
    }

    #[test]
    fn removing_asks_first_and_never_offers_the_provider_in_use() {
        let rows = vec![
            row(
                "anthropic",
                true,
                Check::Models(3),
                Some(Removal {
                    key_file: true,
                    table: false,
                }),
            ),
            row("openrouter", true, Check::Models(9), both()),
        ];
        let mut g = Guide::new(Mode::Manage { session: false }, manage_cx(), rows);
        let t = text(&g);
        assert!(t.contains("Remove a provider") && t.contains("Done"), "{t}");
        g.key(Key::Down);
        g.key(Key::Enter);
        let t = text(&g);
        assert!(t.contains("› openrouter"), "{t}");
        assert!(
            t.contains(
                "deletes [openrouter] in ~/.dizzi/providers.toml and ~/.dizzi/openrouter-key"
            ),
            "{t}"
        );
        assert!(t.contains("anthropic is in use"), "{t}");
        assert!(
            !t.contains("› anthropic") && !t.contains("    anthropic   "),
            "{t}"
        );
        g.key(Key::Enter);
        assert!(text(&g).contains("Remove openrouter?"));
        // Enter on the default keeps it.
        assert_eq!(g.key(Key::Enter), Effect::None);
        g.key(Key::Enter);
        g.key(Key::Down);
        assert_eq!(
            g.key(Key::Enter),
            Effect::Remove {
                name: "openrouter".into(),
                removal: both().unwrap()
            }
        );
        assert_eq!(g.removed(Ok(())), Effect::Recheck);
        assert!(text(&g).contains("✓ removed openrouter"));
        assert_eq!(g.removed(Err("denied".into())), Effect::None);
        assert!(text(&g).contains("could not remove"));
    }

    #[test]
    fn long_notes_and_errors_wrap_under_their_marker_instead_of_being_cut() {
        let mut g = Guide::new(Mode::FirstRun, cx(), Vec::new());
        g.key(Key::Down);
        g.key(Key::Down);
        g.key(Key::Enter);
        let mut r = ready(&["qwen3:4b"], &[]);
        r.notes = vec!["one two three four five six seven eight nine ten eleven twelve".into()];
        g.checked(Ok(r));
        let rows: Vec<String> = g.lines(40).0.iter().map(|l| l.render(None)).collect();
        let at = rows.iter().position(|r| r.starts_with("  ! one")).unwrap();
        let first = rows[at].chars().count();
        // Wrapped at the terminal's width, not some narrower column.
        assert!((30..=40).contains(&first), "{first}: {rows:?}");
        assert!(
            rows[at + 1].starts_with("    ") && !rows[at + 1].trim().is_empty(),
            "{rows:?}"
        );
        let joined = rows[at..].join(" ");
        assert!(joined.contains("twelve"), "nothing is cut: {rows:?}");
        assert!(rows.iter().all(|r| r.chars().count() <= 80), "{rows:?}");
    }

    #[test]
    fn prices_show_per_million_tokens() {
        assert_eq!(
            price_label(&Pricing::Anthropic("claude-opus-5-5".into())),
            "$4 in · $20 out per M tokens"
        );
        assert_eq!(
            price_label(&Pricing::PerMillion(Price {
                input: 0.22,
                output: 0.95,
                cache_read: None
            })),
            "$0.22 in · $0.95 out per M tokens"
        );
        assert_eq!(
            price_label(&Pricing::Anthropic("other".into())),
            "price unknown"
        );
        assert_eq!(price_label(&Pricing::Free), "free");
        assert_eq!(price_label(&Pricing::Plan), "ChatGPT plan");
        assert_eq!(price_label(&Pricing::Unknown), "price unknown");
    }
}
