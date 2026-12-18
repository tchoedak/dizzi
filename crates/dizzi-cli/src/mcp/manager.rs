//! /mcp: private terminal input, never a chat prompt or editor history entry.
use crate::focus::{clean, Line, Style};
use crate::guide::Key;
use crate::guide_term::{key, Frame, Raw};
use crate::theme::Palette;
use anyhow::{bail, Result};
use crossterm::event::{self, Event};
use dizzi_loop::agent::Agent;
use dizzi_loop::mcp::{
    config::{self, Config, Server},
    env_var, import, Mcp, Started,
};
use std::path::Path;

struct Ui(Option<Palette>);

/// Keys to save (`Some`) or delete (`None`), written only with the config.
type Keys = Vec<(String, Option<String>)>;

const BEARER: &str = "Authorization";

impl Ui {
    // Empty rows means a single-line field. Bracketed paste never confirms.
    fn ask(&self, title: &str, rows: &[String], masked: bool) -> Result<Option<(usize, String)>> {
        let _raw = Raw::take()?;
        let mut frame = Frame::default();
        let mut at = 0usize;
        let mut text = String::new();
        let field = rows.is_empty();
        loop {
            let mut lines = vec![Line::new().push(Style::Bold, clean(title))];
            if field {
                lines.push(
                    Line::new()
                        .push(Style::Accent, "› ")
                        .push(
                            Style::Plain,
                            if masked && !text.is_empty() {
                                "••••••••"
                            } else {
                                &text
                            },
                        )
                        .push(Style::Accent, "▏"),
                );
            } else {
                let first = at.saturating_sub(5).min(rows.len().saturating_sub(9));
                for (i, row) in rows.iter().enumerate().skip(first).take(9) {
                    let (style, mark) = if i == at {
                        (Style::Accent, "› ")
                    } else {
                        (Style::Plain, "  ")
                    };
                    lines.push(Line::new().push(style, mark).push(style, clean(row)));
                }
            }
            let hint = if field {
                "Enter continue · Ctrl-U clear · Esc cancel".into()
            } else {
                format!("↑↓ {}/{} · Enter select · Esc back", at + 1, rows.len())
            };
            lines.push(Line::new().push(Style::Dim, hint));
            frame.draw(&lines, None, self.0)?;
            let k = match event::read()? {
                Event::Key(k) => key(k),
                Event::Paste(s) => Some(Key::Paste(s)),
                _ => None,
            };
            match k {
                Some(Key::Esc | Key::Interrupt) => {
                    frame.close(&[], self.0)?;
                    return Ok(None);
                }
                Some(Key::Enter) => {
                    frame.close(&[], self.0)?;
                    return Ok(Some((at, text.trim().to_owned())));
                }
                Some(Key::Up | Key::Char('k')) if !field => at = (at + rows.len() - 1) % rows.len(),
                Some(Key::Down | Key::Char('j')) if !field => at = (at + 1) % rows.len(),
                Some(Key::Char(c)) if field && !c.is_control() => text.push(c),
                Some(Key::Paste(s)) if field => text.push_str(&clean(&s)),
                Some(Key::Clear) if field => text.clear(),
                Some(Key::Backspace) if field => {
                    text.pop();
                }
                _ => {}
            }
        }
    }
    fn pick(&self, title: &str, rows: &[String]) -> Result<Option<usize>> {
        Ok(self.ask(title, rows, false)?.map(|v| v.0))
    }
    fn field(&self, title: &str) -> Result<Option<String>> {
        Ok(self.ask(title, &[], false)?.map(|v| v.1))
    }
    fn confirm(&self, title: &str) -> Result<bool> {
        Ok(self.pick(
            title,
            &[
                "Cancel".into(),
                "Apply and reconnect all enabled servers".into(),
            ],
        )? == Some(1))
    }
    /// Asks for a key and the header it goes in, and points `server` at it.
    fn key(&self, name: &str, server: &mut Server, keys: &mut Keys) -> Result<bool> {
        let header = match self.pick(
            &format!("Where does {name} take its key?"),
            &[
                "Authorization: Bearer <key>".into(),
                "Another header · e.g. X-API-Key".into(),
            ],
        )? {
            None => return Ok(false),
            Some(0) => BEARER.to_string(),
            Some(_) => {
                let Some(h) = self.field("Header name · e.g. X-API-Key")? else {
                    return Ok(false);
                };
                if !config::valid_header(&h) {
                    bail!("A header name is letters, digits, - and _")
                }
                h
            }
        };
        let Some((_, key)) = self.ask(
            "Paste the key · saved to ~/.dizzi (0600), never in mcp.toml",
            &[],
            true,
        )?
        else {
            return Ok(false);
        };
        let key = config::check_secret(&key)?;
        // The saved key replaces whatever else set this header.
        server
            .headers
            .retain(|h, _| !h.eq_ignore_ascii_case(&header));
        server
            .env_headers
            .retain(|h, _| !h.eq_ignore_ascii_case(&header));
        if header.eq_ignore_ascii_case(BEARER) {
            server.bearer_token_env_var = None;
        }
        server.secret_header = Some(header);
        keys.retain(|(n, _)| n != name);
        keys.push((name.to_owned(), Some(key)));
        Ok(true)
    }
    fn add(&self, cfg: &mut Config, root: &Path, http: bool, keys: &mut Keys) -> Result<bool> {
        let Some(name) = self.field("Server name · letters, digits, - or _")? else {
            return Ok(false);
        };
        if !config::valid_name(&name) {
            bail!("Invalid server name (1-32 characters, no double underscore)")
        }
        if cfg.servers.contains_key(&name) {
            bail!("{name} already exists")
        }
        let mut server = Server {
            enabled: true,
            ..Server::default()
        };
        if http {
            let Some(url) = self.field("HTTP endpoint · https://host/mcp")? else {
                return Ok(false);
            };
            server.url = Some(url);
            server.check()?;
            match self.pick(
                &format!("How does {name} authenticate?"),
                &[
                    "API key or token · entered here, saved privately".into(),
                    "OAuth sign-in or none · sign in from its menu after".into(),
                    "Bearer token from an environment variable".into(),
                ],
            )? {
                None => return Ok(false),
                Some(0) => {
                    if !self.key(&name, &mut server, keys)? {
                        return Ok(false);
                    }
                }
                Some(1) => {}
                Some(_) => {
                    let Some((_, var)) =
                        self.ask("Variable NAME only (not the token)", &[], true)?
                    else {
                        return Ok(false);
                    };
                    // A pasted token can itself look like a valid variable name.
                    if env_var(&var).map_or(true, |value| value.is_empty()) {
                        bail!("Bearer variable unset or empty. Export it before starting Dizzi, then enter only its name, or enter the key itself instead.");
                    }
                    server.bearer_token_env_var = Some(var);
                }
            }
        } else {
            let Some(command) = self.field("Executable only · e.g. npx")? else {
                return Ok(false);
            };
            server.command = Some(command);
            loop {
                let Some(arg) = self.field(&format!(
                    "Argument {} · one per line, blank to finish",
                    server.args.len() + 1
                ))?
                else {
                    return Ok(false);
                };
                if arg.is_empty() {
                    break;
                }
                server.args.push(arg);
            }
        }
        server.check()?;
        match self.pick(
            "Where should this server run?",
            &["This workspace".into(), "All workspaces".into()],
        )? {
            None => return Ok(false),
            Some(0) => server.workspaces.push(root.display().to_string()),
            _ => {}
        }
        if !self.confirm(&format!(
            "Trust {name} outside the sandbox? {}",
            super::describe(&server)
        ))? {
            return Ok(false);
        }
        cfg.servers.insert(name, server);
        Ok(true)
    }
    fn import(&self, cfg: &mut Config) -> Result<bool> {
        let mut found = Vec::new();
        let mut problems = Vec::new();
        for source in super::default_sources()? {
            found.extend(super::scan(&source, &mut Vec::new(), &mut problems));
        }
        for p in problems {
            eprintln!("could not read: {}", clean(&p));
        }
        let plan = import::plan(cfg, &found, &[]);
        for (name, why) in &plan.skipped {
            eprintln!("skipped {}: {}", clean(name), clean(why));
        }
        let names: Vec<_> = plan.added.iter().chain(&plan.widened).collect();
        if names.is_empty() {
            bail!("No new Claude Code or Codex servers to import")
        }
        let rows = names
            .iter()
            .map(|n| format!("{n} · {}", super::describe(&plan.config.servers[*n])))
            .collect::<Vec<_>>();
        let Some(i) = self.pick("Import from Claude Code or Codex", &rows)? else {
            return Ok(false);
        };
        let name = names[i];
        for f in found.iter().filter(|f| &f.name == name) {
            for ignored in &f.ignored {
                eprintln!("not imported: {}", clean(ignored));
            }
        }
        if !self.confirm(&format!("Trust outside the sandbox? {}", rows[i]))? {
            return Ok(false);
        }
        cfg.servers
            .insert(name.clone(), plan.config.servers[name].clone());
        Ok(true)
    }
    fn server(
        &self,
        agent: &Agent,
        home: &Path,
        cfg: &mut Config,
        name: &str,
        signed_out: &mut Option<String>,
        keys: &mut Keys,
    ) -> Result<bool> {
        let s = &cfg.servers[name];
        let toggle = if s.enabled { "Disable" } else { "Enable" };
        let mut choices = vec![
            "View tools".into(),
            "Reconnect all".into(),
            toggle.into(),
            "Remove".into(),
        ];
        if s.url.is_some() {
            choices.extend([
                "Sign in with OAuth".into(),
                "Sign out".into(),
                "Set API key".into(),
            ]);
            if s.secret_header.is_some() {
                choices.push("Forget API key".into());
            }
        }
        match self.pick(&format!("{name} · {}", super::describe(s)), &choices)? {
            None => return Ok(false),
            Some(0) => {
                let tools: Vec<_> = agent
                    .workspace
                    .mcp
                    .tools
                    .iter()
                    .filter(|t| t.server == name)
                    .map(|t| {
                        format!(
                            "{} · {}",
                            t.tool,
                            t.definition["description"].as_str().unwrap_or_default()
                        )
                    })
                    .collect();
                if tools.is_empty() {
                    bail!("No tools offered by {name} in this session")
                }
                self.pick(name, &tools)?;
                return Ok(false);
            }
            Some(1) => {}
            Some(2) => {
                if !self.confirm(&format!("{toggle} {name}? MCP runs outside the sandbox."))? {
                    return Ok(false);
                }
                let enabled = !s.enabled;
                cfg.servers.get_mut(name).expect("listed server").enabled = enabled;
            }
            Some(3) => {
                if !self.confirm(&format!(
                    "Remove {name} from mcp.toml? Its saved API key is deleted; saved OAuth credentials are kept."
                ))? {
                    return Ok(false);
                }
                cfg.servers.remove(name);
                keys.push((name.to_owned(), None));
            }
            Some(4) => super::login_cmd(home, name, true)?,
            Some(5) => {
                if !self.confirm(&format!("Forget OAuth credentials for {name}?"))? {
                    return Ok(false);
                }
                super::logout_cmd(home, name)?;
                *signed_out = Some(name.to_owned());
            }
            Some(6) => {
                let mut server = s.clone();
                if !self.key(name, &mut server, keys)? {
                    return Ok(false);
                }
                server.check()?;
                if !self.confirm(&format!("Save the key for {name}?"))? {
                    return Ok(false);
                }
                cfg.servers.insert(name.to_owned(), server);
            }
            Some(_) => {
                if !self.confirm(&format!("Forget the saved API key for {name}?"))? {
                    return Ok(false);
                }
                cfg.servers
                    .get_mut(name)
                    .expect("listed server")
                    .secret_header = None;
                keys.push((name.to_owned(), None));
                // Without its key it may refuse to connect, as on sign out.
                *signed_out = Some(name.to_owned());
            }
        }
        Ok(true)
    }
}

// Only enabled, in-scope servers are attempted. Absence means removal,
// not failure. A new optional server may need login before it can connect.
fn check_reload(previous: &[Started], next: &[Started], signed_out: Option<&str>) -> Result<()> {
    crate::run::check_required(next)?;
    for attempt in next {
        if let Err(reason) = &attempt.result {
            if signed_out != Some(attempt.server.as_str())
                && previous
                    .iter()
                    .any(|old| old.server == attempt.server && old.result.is_ok())
            {
                bail!("could not reconnect {}: {reason}", attempt.server);
            }
        }
    }
    Ok(())
}

pub fn manage(
    agent: &mut Agent,
    home: &Path,
    started: &mut Vec<Started>,
    paint: Option<Palette>,
) -> Result<()> {
    let ui = Ui(paint);
    loop {
        let original = config::load(home)?;
        let root = &agent.workspace.root;
        let mut rows = Vec::new();
        for (name, s) in &original.servers {
            let status = if !s.enabled {
                "disabled".into()
            } else if !s.applies_in(root) {
                "other workspace".into()
            } else {
                match started
                    .iter()
                    .find(|v| &v.server == name)
                    .map(|v| &v.result)
                {
                    None => "not connected".into(),
                    Some(Ok((_, n, _))) => format!("connected · {n} tools"),
                    Some(Err(e)) => format!("failed · {e}"),
                }
            };
            rows.push(format!("{name} · {} · {status}", s.kind()));
        }
        let count = rows.len();
        rows.extend([
            "+ Add local server (stdio)".into(),
            "+ Add remote server (HTTP)".into(),
            "Import from Claude Code or Codex".into(),
            "Reload config and reconnect all".into(),
            "Done".into(),
        ]);
        let Some(i) = ui.pick(
            &format!(
                "MCP servers · {} tools in session",
                agent.workspace.mcp.tools.len()
            ),
            &rows,
        )?
        else {
            return Ok(());
        };
        let mut cfg = original.clone();
        let mut signed_out = None;
        let mut keys = Keys::new();
        let action = match i.checked_sub(count) {
            None => ui.server(
                agent,
                home,
                &mut cfg,
                original.servers.keys().nth(i).expect("listed server"),
                &mut signed_out,
                &mut keys,
            ),
            Some(0) => ui.add(&mut cfg, root, false, &mut keys),
            Some(1) => ui.add(&mut cfg, root, true, &mut keys),
            Some(2) => ui.import(&mut cfg),
            Some(3) => Ok(true),
            _ => return Ok(()),
        };
        match action {
            Err(e) => {
                eprintln!("MCP: {}", clean(&format!("{e:#}")));
                continue;
            }
            Ok(false) => continue,
            Ok(true) => {}
        }
        if config::load(home)? != original {
            bail!("mcp.toml changed while editing; reopen /mcp")
        }
        // The servers read their keys from disk as they connect: write them
        // first, and put the old ones back unless the config is saved too.
        let before = write_keys(home, &keys)?;
        let applied = apply(agent, home, &cfg, &original, started, signed_out.as_deref());
        if !matches!(applied, Ok(true)) {
            write_keys(home, &before)?;
        }
        applied?;
    }
}

/// Reconnects with `cfg` and saves it. False if the reconnect lost a live
/// server, and nothing was changed.
fn apply(
    agent: &mut Agent,
    home: &Path,
    cfg: &Config,
    original: &Config,
    started: &mut Vec<Started>,
    signed_out: Option<&str>,
) -> Result<bool> {
    eprintln!("MCP: connecting enabled servers…");
    let (mcp, status) = Mcp::start(cfg, home, &agent.workspace.root, &env_var);
    if let Err(e) = check_reload(started, &status, signed_out) {
        eprintln!(
            "MCP: {}. Keeping the previous connections and configuration.",
            clean(&e.to_string())
        );
        return Ok(false);
    }
    if cfg != original {
        if config::load(home)? != *original {
            bail!("mcp.toml changed while connecting; reopen /mcp")
        }
        config::save(home, cfg)?;
    }
    agent.replace_mcp(mcp)?;
    *started = status;
    eprintln!(
        "MCP: {} tools available next turn",
        agent.workspace.mcp.tools.len()
    );
    Ok(true)
}

/// Saves or deletes each key; what was there before, to put back. A
/// failure part way puts back what it had written.
fn write_keys(home: &Path, keys: &Keys) -> Result<Keys> {
    let mut before = Keys::new();
    for (name, key) in keys {
        let old = config::load_secret(home, name)?;
        let written = match key {
            Some(k) => config::save_secret(home, name, k),
            None => config::forget_secret(home, name).map(|_| ()),
        };
        if let Err(e) = written {
            write_keys(home, &before)?;
            return Err(e);
        }
        before.insert(0, (name.clone(), old));
    }
    Ok(before)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn written_keys_can_be_put_back_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let (old, new) = (
            format!("o{}", std::process::id()),
            format!("n{}", std::process::id()),
        );
        config::save_secret(home, "a", &old).unwrap();
        let before = write_keys(
            home,
            &vec![
                ("a".into(), Some(new.clone())),
                ("b".into(), Some(new.clone())),
                ("a".into(), None),
            ],
        )
        .unwrap();
        assert_eq!(config::load_secret(home, "a").unwrap(), None);
        assert_eq!(config::load_secret(home, "b").unwrap(), Some(new));
        write_keys(home, &before).unwrap();
        assert_eq!(config::load_secret(home, "a").unwrap(), Some(old));
        assert_eq!(config::load_secret(home, "b").unwrap(), None);
    }
    #[test]
    fn failed_reconnect_preserves_live_optional_servers_but_not_intentional_removals() {
        let live = [Started {
            server: "local".into(),
            required: false,
            result: Ok(("current".into(), 3, 0)),
        }];
        let failed = [Started {
            result: Err("unreachable".into()),
            ..live[0].clone()
        }];
        let err = check_reload(&live, &failed, None).unwrap_err().to_string();
        assert!(err.contains("local") && err.contains("unreachable"));
        assert!(check_reload(&live, &failed, Some("other")).is_err());
        assert!(check_reload(&live, &failed, Some("local")).is_ok());
        assert!(check_reload(&live, &[], None).is_ok());
        assert!(check_reload(&[], &failed, None).is_ok());
        assert!(check_reload(&failed, &failed, None).is_ok());
    }
}
