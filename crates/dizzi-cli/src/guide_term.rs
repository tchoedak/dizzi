//! Runs the guided provider setup (`guide.rs`) at the terminal: reads keys
//! in raw mode, runs each check on a thread so Esc still stops it, saves
//! what checked out, and draws the guide's lines in place below the
//! scrollback, as the prompt draws itself. When the guide is over, only its
//! answers stay on screen.

use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, bail, Context as _, Result};
use crossterm::cursor::{Hide, MoveToColumn, MoveUp, Show};
use crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use crossterm::terminal::{self, Clear, ClearType};
use crossterm::{execute, queue};
use dizzi_loop::anthropic;
use dizzi_loop::api::{Effort, Pricing, Provider};
use dizzi_loop::providers;
use dizzi_loop::setup::{self, Configured, Target};

use crate::focus::{Line, Style};
use crate::guide::{price_label, Check, Context, Effect, Guide, Key, Mode, Picked, Ready, Row};
use crate::theme::Palette;

/// The first-run guide is offered unless `DIZZI_SETUP=off` (its ablation:
/// dizzi then stops with the missing key, as before the guide).
pub fn offered() -> bool {
    std::env::var("DIZZI_SETUP").map_or(true, |v| v != "off")
}

/// The guide can run: both ends of the conversation are a terminal.
pub fn interactive() -> bool {
    io::stdin().is_terminal() && io::stderr().is_terminal()
}

fn context(home: &Path, current: Option<(String, String)>, effort: Effort) -> Context {
    Context {
        home: crate::run::tilde(home),
        anthropic_url: anthropic::base_url(),
        anthropic_env: anthropic::env_key().is_some(),
        current,
        effort,
    }
}

/// The guide for a first run, under a banner that says why it opened.
pub fn first_run(
    home: &Path,
    paint: Option<Palette>,
    current: Option<(String, String)>,
    effort: Effort,
) -> Result<Option<Picked>> {
    let banner = Line::new()
        .push(Style::Accent, "[-_-]")
        .push(Style::Dim, "ᶻ")
        .push(
            Style::Bold,
            format!("  dizzi {}", env!("CARGO_PKG_VERSION")),
        )
        .push(Style::Dim, " · no model set up yet");
    eprintln!("{}\n", banner.render(paint));
    let g = Guide::new(Mode::FirstRun, context(home, current, effort), Vec::new());
    run(g, home, paint)
}

/// The guide `/providers` (`session`) and `dizzi providers` open: the list,
/// each provider checked live, then what to do.
pub fn manage(
    home: &Path,
    paint: Option<Palette>,
    current: Option<(String, String)>,
    effort: Effort,
    session: bool,
) -> Result<Option<Picked>> {
    eprintln!(
        "{}",
        Line::new()
            .push(Style::Accent, "  [o_o] ")
            .push(Style::Dim, "checking providers ...")
            .render(paint)
    );
    let rows = rows(home)?;
    // The line above is replaced by the guide.
    eprint!("\x1b[1A\r\x1b[2K");
    let g = Guide::new(
        Mode::Manage { session },
        context(home, current, effort),
        rows,
    );
    run(g, home, paint)
}

/// The key to check `c` with: Anthropic's from the environment where it is
/// set, else the provider's key file.
fn key_for(home: &Path, c: &Configured) -> Result<Option<String>> {
    if c.target.key == setup::KeyNeed::SignIn {
        return dizzi_loop::chatgpt::access_token(home).map(Some);
    }
    if c.env_key {
        return Ok(anthropic::env_key());
    }
    providers::read_key(home, &c.target.name)
}

/// Every provider, each checked live at once. Anthropic and OpenAI that
/// are not set up are not checked; Ollama always is, since it is built in.
pub fn rows(home: &Path) -> Result<Vec<Row>> {
    let found = providers::found(home, anthropic::env_key().is_some())?;
    let list = setup::configured(&found, &anthropic::base_url(), &crate::run::tilde(home))?;
    let handles: Vec<_> = list
        .into_iter()
        .map(|c| {
            let home = home.to_path_buf();
            thread::spawn(move || {
                let check = if !c.set_up && c.target.name != providers::OLLAMA {
                    Check::NotSetUp
                } else {
                    match key_for(&home, &c) {
                        Ok(key) => match providers::list_models(&c.target, key.as_deref()) {
                            Ok(m) => Check::Models(m.len()),
                            Err(e) => Check::Failed(e),
                        },
                        Err(e) => Check::Failed(format!("{e:#}")),
                    }
                };
                Row { c, check }
            })
        })
        .collect();
    handles
        .into_iter()
        .map(|h| h.join().map_err(|_| anyhow!("a provider check panicked")))
        .collect()
}

/// After `target`'s models listed with `key`: saves the key and the host's
/// table, and gathers what the model step shows.
fn ready(home: &Path, target: &Target, key: Option<&str>, models: Vec<String>) -> Result<Ready> {
    let shown = crate::run::tilde(home);
    let saved_key = key
        .map(|k| providers::save_key(home, &target.name, k))
        .transpose()?;
    if let Some(t) = &target.table {
        providers::save_table(home, &target.name, t)?;
    }
    let table = target
        .table
        .as_ref()
        .map(|_| format!("[{}] to {shown}/{}", target.name, providers::FILE));
    let found = match (&saved_key, table) {
        (Some(p), None) => (
            "key".to_string(),
            format!("works · saved to {}", crate::run::tilde(p)),
        ),
        (Some(p), Some(t)) => (
            "key".to_string(),
            format!("works · saved to {}, {t}", crate::run::tilde(p)),
        ),
        (None, table) => (
            "server".to_string(),
            format!(
                "{} · {} model{}{}",
                target.host(),
                models.len(),
                if models.len() == 1 { "" } else { "s" },
                table.map_or(String::new(), |t| format!(" · saved {t}")),
            ),
        ),
    };
    let provider: Provider = target.name.parse()?;
    let mut priced = Vec::new();
    let mut known = false;
    for id in models {
        let p = providers::pricing(home, &provider, &id)?;
        known |= !matches!(p, Pricing::Unknown);
        priced.push((id, price_label(&p)));
    }
    let model = crate::run::build_model(home, &provider)
        .with_context(|| format!("{} was saved but does not load", target.name))?;
    let efforts = Effort::ALL
        .into_iter()
        .filter(|e| matches!(model.effort(*e), Ok(Some(_))))
        .collect();
    let mut notes = Vec::new();
    if target.name == providers::OLLAMA {
        notes.push(
            "Ollama cuts a prompt past its context length without saying so, and dizzi's \
             system prompt alone is several thousand tokens: run Ollama with \
             OLLAMA_CONTEXT_LENGTH=32768 or more"
                .to_string(),
        );
    }
    if !known {
        notes.push(format!(
            "dizzi has no prices for {}: cost shows \"price unknown\" until you add \
             [{}.prices.\"<model>\"] to {shown}/{}",
            target.name,
            target.name,
            providers::FILE
        ));
    }
    Ok(Ready {
        found,
        models: priced,
        efforts,
        notes,
    })
}

/// What a key event means to the guide.
pub(crate) fn key(k: KeyEvent) -> Option<Key> {
    if k.kind != KeyEventKind::Press {
        return None;
    }
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    Some(match k.code {
        KeyCode::Char('c' | 'd') if ctrl => Key::Interrupt,
        KeyCode::Char('u') if ctrl => Key::Clear,
        KeyCode::Char(_) if ctrl => return None,
        KeyCode::Char(c) => Key::Char(c),
        KeyCode::Enter => Key::Enter,
        KeyCode::Esc => Key::Esc,
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::Left => Key::Left,
        KeyCode::Right => Key::Right,
        _ => return None,
    })
}

/// The terminal while the guide has it: raw, with bracketed paste. Put
/// back however the guide ends, an error included.
pub(crate) struct Raw;

impl Raw {
    pub(crate) fn take() -> io::Result<Raw> {
        terminal::enable_raw_mode()?;
        execute!(io::stderr(), EnableBracketedPaste)?;
        Ok(Raw)
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        let _ = execute!(io::stderr(), DisableBracketedPaste, Show);
        let _ = terminal::disable_raw_mode();
    }
}

/// The guide's lines on screen, redrawn in place.
#[derive(Default)]
pub(crate) struct Frame {
    /// The frame row the cursor is on.
    row: usize,
}

impl Frame {
    pub(crate) fn width() -> usize {
        match terminal::size() {
            Ok((w, _)) if w > 0 => w as usize,
            _ => 80,
        }
    }

    /// Erases the frame drawn so far, leaving the cursor where it began.
    fn erase(&mut self, buf: &mut Vec<u8>) -> io::Result<()> {
        queue!(buf, MoveToColumn(0))?;
        if self.row > 0 {
            queue!(buf, MoveUp(self.row as u16))?;
        }
        queue!(buf, Clear(ClearType::FromCursorDown))?;
        self.row = 0;
        Ok(())
    }

    pub(crate) fn draw(
        &mut self,
        lines: &[Line],
        cursor: Option<(usize, usize)>,
        paint: Option<Palette>,
    ) -> io::Result<()> {
        let width = Self::width();
        let mut buf: Vec<u8> = Vec::new();
        write!(buf, "\x1b[?2026h")?;
        self.erase(&mut buf)?;
        let drawn: Vec<String> = lines
            .iter()
            .map(|l| l.clone().fit(width).render(paint))
            .collect();
        write!(buf, "{}", drawn.join("\r\n"))?;
        let last = drawn.len().saturating_sub(1);
        match cursor {
            Some((r, c)) if r <= last => {
                if last > r {
                    queue!(buf, MoveUp((last - r) as u16))?;
                }
                queue!(buf, MoveToColumn(c.min(width - 1) as u16), Show)?;
                self.row = r;
            }
            _ => {
                queue!(buf, Hide)?;
                self.row = last;
            }
        }
        write!(buf, "\x1b[?2026l")?;
        let mut err = io::stderr().lock();
        err.write_all(&buf)?;
        err.flush()
    }

    /// Replaces the frame with `lines`, which stay in the scrollback.
    pub(crate) fn close(&mut self, lines: &[Line], paint: Option<Palette>) -> io::Result<()> {
        let mut buf: Vec<u8> = Vec::new();
        self.erase(&mut buf)?;
        for l in lines {
            write!(buf, "{}\r\n", l.clone().fit(Self::width()).render(paint))?;
        }
        let mut err = io::stderr().lock();
        err.write_all(&buf)?;
        err.flush()
    }
}

/// A check running on its thread, and what it was asked.
struct Pending {
    rx: mpsc::Receiver<std::result::Result<Vec<String>, String>>,
    target: Target,
    key: Option<String>,
    /// A sign-in's URL, once it has opened the browser.
    url: Option<mpsc::Receiver<String>>,
}

/// The ChatGPT plan's check: signs in through the browser unless already
/// signed in (sending the URL on `url`), then lists the plan's models.
fn sign_in_models(
    home: &Path,
    t: &Target,
    url: &mpsc::Sender<String>,
) -> std::result::Result<Vec<String>, String> {
    let say = |e: anyhow::Error| format!("{e:#}");
    if !dizzi_loop::chatgpt::ready(home).map_err(say)? {
        dizzi_loop::chatgpt::sign_in(home, &mut |u| {
            let _ = url.send(u.to_string());
        })
        .map_err(say)?;
    }
    let token = dizzi_loop::chatgpt::access_token(home).map_err(say)?;
    providers::list_models(t, Some(&token))
}

/// What a frame showed: its lines, its cursor and the width it was drawn at.
pub(crate) type Shown = (Vec<Line>, Option<(usize, usize)>, usize);

/// Runs `g` to its end: the model picked, or none.
pub fn run(mut g: Guide, home: &Path, paint: Option<Palette>) -> Result<Option<Picked>> {
    if !interactive() {
        bail!("the provider guide needs a terminal");
    }
    let raw = Raw::take().context("take the terminal")?;
    let mut frame = Frame::default();
    let mut pending: Option<Pending> = None;
    // What is on screen: redrawn only when it would change (a key, a
    // check's answer, a resize), so a reader never catches half a frame.
    let mut shown: Option<Shown> = None;
    loop {
        let width = Frame::width();
        let (lines, cursor) = g.lines(width);
        let now = (lines, cursor, width);
        if shown.as_ref() != Some(&now) {
            frame.draw(&now.0, now.1, paint)?;
            shown = Some(now);
        }
        if let Some(p) = &pending {
            if let Some(u) = p.url.as_ref().and_then(|u| u.try_recv().ok()) {
                g.busy = Some(format!(
                    "Continue with ChatGPT in your browser. If it did not open, go to {u}"
                ));
                continue;
            }
            match p.rx.try_recv() {
                Ok(r) => {
                    g.busy = None;
                    let p = pending.take().expect("a pending check");
                    let r = r.and_then(|models| {
                        ready(home, &p.target, p.key.as_deref(), models)
                            .map_err(|e| format!("could not save: {e:#}"))
                    });
                    g.checked(r);
                    continue;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    pending = None;
                    g.busy = None;
                    g.checked(Err("the check stopped without an answer".into()));
                    continue;
                }
            }
        }
        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        let k = match event::read()? {
            Event::Key(k) => key(k),
            Event::Paste(s) => Some(Key::Paste(s)),
            _ => None,
        };
        let Some(k) = k else { continue };
        let mut effect = g.key(k);
        if pending.is_some() && !g.checking() {
            // Stopped: the thread's answer is dropped with the channel.
            pending = None;
            g.busy = None;
        }
        loop {
            effect = match effect {
                Effect::None => break,
                Effect::Check { target, key } => {
                    let (tx, rx) = mpsc::channel();
                    let (t, k) = (target.clone(), key.clone());
                    let url = if t.key == setup::KeyNeed::SignIn {
                        let (utx, urx) = mpsc::channel();
                        let h = home.to_path_buf();
                        thread::spawn(move || {
                            let _ = tx.send(sign_in_models(&h, &t, &utx));
                        });
                        Some(urx)
                    } else {
                        thread::spawn(move || {
                            let _ = tx.send(providers::list_models(&t, k.as_deref()));
                        });
                        None
                    };
                    pending = Some(Pending {
                        rx,
                        target,
                        key,
                        url,
                    });
                    break;
                }
                Effect::Remove { name, removal } => {
                    let r = providers::remove(home, &name, &removal).map_err(|e| format!("{e:#}"));
                    g.removed(r)
                }
                Effect::Recheck => {
                    g.busy = Some("checking providers ...".into());
                    let width = Frame::width();
                    let (lines, cursor) = g.lines(width);
                    frame.draw(&lines, cursor, paint)?;
                    shown = Some((lines, cursor, width));
                    let rows = rows(home);
                    g.busy = None;
                    g.set_rows(rows?);
                    break;
                }
                Effect::Done(picked) => {
                    let mut closing = g.closing(picked.as_ref());
                    if !closing.is_empty() {
                        // A blank line before whatever follows: the banner,
                        // or the prompt's next frame.
                        closing.push(Line::new());
                    }
                    frame.close(&closing, paint)?;
                    drop(raw);
                    return Ok(picked);
                }
            };
        }
    }
}
