//! Runs failover setup (`failover_wizard.rs`) at the terminal: probes what
//! is set up on a thread while the door shows, resolves a typed model,
//! appends to `failover.toml`, and draws the wizard's lines in place, as
//! the provider guide does. When it is over, only its record stays.
//!
//! The probe is read-only: each set-up provider's model list (no tokens),
//! the reviewer's family, the chain, and the model each recent session
//! started on, read from the first line of its transcript.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context as _, Result};
use crossterm::event::{self, Event};
use dizzi_loop::api::{parse_model, Provider, Settings, Usage};
use dizzi_loop::failover::{self, Candidate, Entry, Review};
use dizzi_loop::failover_setup as rules;

use crate::failover_wizard::{Effect, Listed, Offer, Probe, Session, Wizard};
use crate::focus::Line;
use crate::guide::Key;
use crate::guide_term::{interactive, key, Frame, Raw, Shown};
use crate::theme::Palette;

/// Failover setup is offered unless `DIZZI_FAILOVER_SETUP=off`, which turns
/// off the wizard and the usage scan together (its ablation: the run-out
/// stop says what ran out, as before, and `/failover setup` is refused).
pub fn offered() -> bool {
    std::env::var("DIZZI_FAILOVER_SETUP").map_or(true, |v| v != "off")
}

/// The offer for `settings` at `home`: its billing, whether it can be sent
/// to (a key, a level for the effort), and its output price.
fn offer(home: &Path, settings: Settings, ready: &Result<(), String>) -> Offer {
    let pricing = dizzi_loop::providers::pricing(home, &settings.provider, &settings.model);
    let out_price = pricing.ok().and_then(|p| {
        p.dollars(&Usage {
            output: 1_000_000,
            ..Usage::default()
        })
    });
    let entry = Entry {
        model: settings.model_label(),
        metered: false,
        context: None,
    };
    Offer {
        candidate: Candidate {
            billing: crate::run::billing(home, &settings.provider, &settings.model),
            entry,
            settings,
            ready: ready.clone(),
        },
        out_price,
    }
}

/// Whether `provider` can be sent to with the session's effort.
fn readiness(home: &Path, provider: &Provider, base: &Settings) -> Result<(), String> {
    match crate::run::build_model(home, provider) {
        Ok(m) => m
            .effort(base.effort)
            .map(|_| ())
            .map_err(|e| format!("{e:#}")),
        Err(e) => Err(format!("cannot be sent to: {e:#}")),
    }
}

/// A typed `provider:model`, as a fallback would be taken.
fn resolve(home: &Path, base: &Settings, model: &str) -> Result<Offer, String> {
    let (provider, name) = parse_model(model).map_err(|e| format!("{e:#}"))?;
    let ready = readiness(home, &provider, base);
    if let Err(e) = &ready {
        return Err(format!("{model} {e}"));
    }
    let settings = Settings {
        provider,
        model: name,
        ..base.clone()
    };
    Ok(offer(home, settings, &ready))
}

/// The models each recent session started on: the first line of each
/// transcript in `dir` started within the window. A transcript last
/// written before the window began cannot have started inside it, so only
/// recent files are read. A directory that does not exist holds none; one
/// that does not read is an error the wizard states.
pub fn starts(dir: &Path, now: i64) -> Result<Vec<String>> {
    let since = now - rules::START_WINDOW_SECS;
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("read {}", dir.display())),
    };
    let mut out = Vec::new();
    for e in entries {
        let e = e.with_context(|| format!("read {}", dir.display()))?;
        let path = e.path();
        if path.extension().and_then(|x| x.to_str()) != Some("jsonl") {
            continue;
        }
        let modified = e
            .metadata()
            .and_then(|m| m.modified())
            .with_context(|| format!("read {}", path.display()))?;
        let secs = modified
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        if secs < since {
            continue;
        }
        let mut first = String::new();
        BufReader::new(
            std::fs::File::open(&path).with_context(|| format!("read {}", path.display()))?,
        )
        .read_line(&mut first)
        .with_context(|| format!("read {}", path.display()))?;
        // A transcript that does not start with a session entry (one being
        // created, or not dizzi's) started no session to count.
        if let Some((label, at)) = rules::session_start(first.trim_end()) {
            if at >= since {
                out.push(label);
            }
        }
    }
    Ok(out)
}

/// Every set-up provider's models as offers, with the session's model
/// among them even where its provider did not list it.
fn listed(home: &Path, base: &Settings) -> Vec<Listed> {
    let mut out: Vec<Listed> = Vec::new();
    for (name, models) in crate::run::list_providers(home) {
        let models = models.and_then(|ids| {
            let provider: Provider = name.parse().map_err(|e| format!("{e:#}"))?;
            let ready = readiness(home, &provider, base);
            // A model that is not for chat (embeddings, speech) is neither a
            // session's model nor a fallback.
            Ok(ids
                .into_iter()
                .filter(|id| rules::for_chat(id))
                .map(|id| {
                    let s = Settings {
                        provider: provider.clone(),
                        model: id,
                        ..base.clone()
                    };
                    offer(home, s, &ready)
                })
                .collect::<Vec<_>>())
        });
        out.push(Listed {
            provider: name,
            models,
        });
    }
    let current = base.model_label();
    let mine = base.provider.name();
    let present = out
        .iter()
        .filter_map(|l| l.models.as_ref().ok())
        .flatten()
        .any(|o| o.label() == current);
    if !present {
        let ready = readiness(home, &base.provider, base);
        let o = offer(home, base.clone(), &ready);
        match out.iter_mut().find(|l| l.provider == mine) {
            Some(Listed { models: Ok(m), .. }) => m.insert(0, o),
            // A listing that failed keeps its error; the session's model
            // stays reachable under it.
            Some(l) => {
                let err = l.models.clone().err().unwrap_or_default();
                l.provider = format!("{mine} ({err})");
                l.models = Ok(vec![o]);
            }
            None => out.insert(
                0,
                Listed {
                    provider: mine.to_string(),
                    models: Ok(vec![o]),
                },
            ),
        }
    }
    out
}

fn probe(home: &Path, base: &Settings, review: bool) -> Result<Probe> {
    // A chain that does not read is shown, never emptied by an append.
    let chain = failover::load(home)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let starts = starts(&home.join("sessions"), now).map_err(|e| format!("{e:#}"));
    // last.json holds preferences; one that does not read was said out
    // loud when the session started, so here it only breaks no tie.
    let last = crate::last::load(home)
        .ok()
        .and_then(|l| l.model)
        .and_then(|m| parse_model(&m).ok())
        .map(|(provider, model)| {
            Settings {
                provider,
                model,
                ..Settings::default()
            }
            .model_label()
        });
    Ok(Probe {
        providers: listed(home, base),
        review: if review {
            crate::run::reviewer_family(home)
        } else {
            Review::Off
        },
        file_exists: failover::path(home).exists(),
        chain,
        starts,
        last,
    })
}

/// Opens failover setup over the session. `review` is whether this
/// session's turns go to review. Returns whether anything was written.
pub fn run(home: &Path, paint: Option<Palette>, s: Session, review: bool) -> Result<bool> {
    if !interactive() {
        bail!("failover setup needs a terminal");
    }
    let base = s.settings.clone();
    let mut w = Wizard::new(s);
    let (tx, rx) = mpsc::channel();
    {
        let (home, base) = (home.to_path_buf(), base.clone());
        thread::spawn(move || {
            let _ = tx.send(probe(&home, &base, review).map_err(|e| format!("{e:#}")));
        });
    }
    let mut probe_rx = Some(rx);
    let raw = Raw::take().context("take the terminal")?;
    let mut frame = Frame::default();
    let mut shown: Option<Shown> = None;
    let mut wrote = false;
    loop {
        if let Some(r) = probe_rx.as_ref() {
            match r.try_recv() {
                Ok(p) => {
                    probe_rx = None;
                    w.probed(p);
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    probe_rx = None;
                    w.probed(Err("the probe stopped without an answer".into()));
                }
            }
        }
        let width = Frame::width();
        let (lines, cursor) = w.lines(width);
        let now = (lines, cursor, width);
        if shown.as_ref() != Some(&now) {
            frame.draw(&now.0, now.1, paint)?;
            shown = Some(now);
        }
        if w.finished() {
            break;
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
        match w.key(k) {
            Effect::None => {}
            Effect::Resolve(m) => {
                redraw(&w, &mut frame, &mut shown, paint)?;
                w.resolved(resolve(home, &base, &m));
            }
            Effect::Write(added) => {
                redraw(&w, &mut frame, &mut shown, paint)?;
                let r = failover::append(home, &added).map_err(|e| format!("{e:#}"));
                wrote |= r.is_ok();
                w.wrote(r);
            }
            Effect::Done => break,
        }
    }
    let mut closing = w.closing();
    closing.push(Line::new());
    frame.close(&closing, paint)?;
    drop(raw);
    Ok(wrote)
}

/// Draws the wizard now, before work that blocks the loop.
fn redraw(
    w: &Wizard,
    frame: &mut Frame,
    shown: &mut Option<Shown>,
    paint: Option<Palette>,
) -> Result<()> {
    let width = Frame::width();
    let (lines, cursor) = w.lines(width);
    frame.draw(&lines, cursor, paint)?;
    *shown = Some((lines, cursor, width));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_counts_sessions_begun_in_the_window_by_their_first_model() {
        let dir = tempfile::tempdir().unwrap();
        let line = |provider: &str, model: &str, at: &str| {
            serde_json::json!({"type": "system", "subtype": "dizzi_session",
                "provider": provider, "model": model, "timestamp": at})
            .to_string()
                + "\n{\"type\":\"user\"}\n"
        };
        let real = SystemTime::now();
        let now = real.duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
        let ago =
            |days: u64| dizzi_loop::transcript::rfc3339(real - Duration::from_secs(days * 86_400));
        std::fs::write(
            dir.path().join("a.jsonl"),
            line("anthropic", "claude-opus-5-5", &ago(4)),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("b.jsonl"),
            line("openai", "gpt-5.5", &ago(1)),
        )
        .unwrap();
        // Started before the window, though written since: not counted.
        std::fs::write(
            dir.path().join("old.jsonl"),
            line("openai", "gpt-4.1", &ago(60)),
        )
        .unwrap();
        std::fs::write(dir.path().join("empty.jsonl"), "").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "x").unwrap();
        let mut got = starts(dir.path(), now).unwrap();
        got.sort();
        assert_eq!(got, ["claude-opus-5-5", "openai:gpt-5.5"]);
        assert!(starts(&dir.path().join("none"), now).unwrap().is_empty());
        // Files untouched since before the window are not even read.
        assert!(starts(dir.path(), now + 400 * 86_400).unwrap().is_empty());
    }
}
