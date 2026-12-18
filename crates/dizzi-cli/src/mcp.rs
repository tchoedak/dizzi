//! `dizzi mcp`: onboard MCP servers. `import` absorbs them from Claude Code
//! and Codex profiles into `~/.dizzi/mcp.toml`; `list` shows them; `check`
//! connects and shows each server's tools and what they cost in context;
//! `login` and `logout` handle OAuth. Header and environment values are
//! never printed: they are often tokens.

pub mod manager;

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use dizzi_loop::mcp::{client::Client, config, env_var, import, oauth};
use serde_json::Value;

/// `path` with the home directory as `~`.
fn tilde(p: &Path) -> String {
    match dizzi_contracts::paths::user_home() {
        Ok(h) => match p.strip_prefix(&h) {
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => p.display().to_string(),
        },
        Err(_) => p.display().to_string(),
    }
}

/// The profiles to read: every `~/.claude*` and `~/.codex*` directory,
/// `~/.claude.json` (where Claude Code keeps its default profile's state),
/// and `$CLAUDE_CONFIG_DIR` and `$CODEX_HOME` if they are elsewhere.
pub fn default_sources() -> Result<Vec<PathBuf>> {
    let home = dizzi_contracts::paths::user_home()?;
    let mut out = Vec::new();
    for e in fs::read_dir(&home).with_context(|| format!("list {}", home.display()))? {
        let p = e?.path();
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let profile = name.starts_with(".claude") || name.starts_with(".codex");
        if profile && (p.is_dir() || name == ".claude.json") {
            out.push(p);
        }
    }
    for v in ["CLAUDE_CONFIG_DIR", "CODEX_HOME"] {
        if let Some(d) = std::env::var_os(v)
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
        {
            if !out.contains(&d) {
                out.push(d);
            }
        }
    }
    out.sort();
    Ok(out)
}

fn read_json(p: &Path) -> Result<Value> {
    let t = fs::read_to_string(p).with_context(|| format!("read {}", p.display()))?;
    serde_json::from_str(&t).with_context(|| format!("parse {}", p.display()))
}

/// Everything found in one profile directory (or a `.claude.json`), and
/// the files it read.
fn scan(source: &Path, read: &mut Vec<String>, problems: &mut Vec<String>) -> Vec<import::Found> {
    let mut found = Vec::new();
    let claude_state = |f: &Path,
                        found: &mut Vec<import::Found>,
                        read: &mut Vec<String>,
                        problems: &mut Vec<String>| {
        match read_json(f) {
            Ok(v) => {
                read.push(tilde(f));
                let label = tilde(f);
                found.extend(import::claude_json(&label, &v));
                for (project, names) in import::approved_project_files(&v) {
                    let pf = Path::new(&project).join(".mcp.json");
                    if !pf.exists() {
                        continue;
                    }
                    match read_json(&pf) {
                        Ok(pv) => {
                            read.push(tilde(&pf));
                            found.extend(import::claude_project_file(
                                &tilde(&pf),
                                &project,
                                names.as_deref(),
                                &pv,
                            ));
                        }
                        Err(e) => problems.push(format!("{e:#}")),
                    }
                }
            }
            Err(e) => problems.push(format!("{e:#}")),
        }
    };
    if source.is_file() {
        claude_state(source, &mut found, read, problems);
        return found;
    }
    let codex = source.join("config.toml");
    if codex.exists() {
        let r = fs::read_to_string(&codex)
            .map_err(|e| format!("read {}: {e}", codex.display()))
            .and_then(|t| import::codex_config_text(&tilde(&codex), &t));
        match r {
            Ok(f) => {
                read.push(tilde(&codex));
                found.extend(f);
            }
            Err(e) => problems.push(e),
        }
    }
    let state = source.join(".claude.json");
    if state.exists() {
        claude_state(&state, &mut found, read, problems);
    }
    let settings = source.join("settings.json");
    if settings.exists() {
        match read_json(&settings) {
            Ok(v) => {
                read.push(tilde(&settings));
                found.extend(import::claude_settings(&tilde(&settings), &v));
            }
            Err(e) => problems.push(format!("{e:#}")),
        }
    }
    found
}

pub fn import_cmd(
    home: &Path,
    from: Vec<PathBuf>,
    names: Vec<String>,
    dry_run: bool,
) -> Result<()> {
    let sources = if from.is_empty() {
        default_sources()?
    } else {
        from
    };
    let (mut read, mut problems, mut found) = (Vec::new(), Vec::new(), Vec::new());
    for s in &sources {
        if !s.exists() {
            problems.push(format!("{} does not exist", s.display()));
            continue;
        }
        found.extend(scan(s, &mut read, &mut problems));
    }
    let existing = config::load(home)?;
    let plan = import::plan(&existing, &found, &names);
    println!(
        "read: {}",
        if read.is_empty() {
            "nothing".into()
        } else {
            read.join(", ")
        }
    );
    let list = |v: &[String]| {
        if v.is_empty() {
            "none".to_string()
        } else {
            v.join(", ")
        }
    };
    println!("added: {}", list(&plan.added));
    if !plan.unchanged.is_empty() {
        println!("already there: {}", list(&plan.unchanged));
    }
    if !plan.widened.is_empty() {
        println!("now in more workspaces: {}", list(&plan.widened));
    }
    for (n, s) in &plan.config.servers {
        if plan.added.contains(n) {
            println!("  {n}: {}", describe(s));
        }
    }
    if !plan.skipped.is_empty() {
        println!("not imported:");
        for (n, why) in &plan.skipped {
            println!("  {n}: {why}");
        }
    }
    // The same note from several scopes is said once, with a count.
    let mut ignored: std::collections::BTreeMap<(String, String), Vec<String>> = Default::default();
    for f in found
        .iter()
        .filter(|f| plan.added.contains(&f.name) || plan.widened.contains(&f.name))
    {
        for i in &f.ignored {
            ignored
                .entry((f.name.clone(), i.clone()))
                .or_default()
                .push(f.origin.clone());
        }
    }
    if !ignored.is_empty() {
        println!("settings not carried over:");
        for ((n, i), origins) in ignored {
            let at = match origins.as_slice() {
                [one] => one.clone(),
                many => format!("in {} places", many.len()),
            };
            println!("  {n} ({at}): {i}");
        }
    }
    for p in &problems {
        eprintln!("could not read: {p}");
    }
    let changed = !plan.added.is_empty() || !plan.widened.is_empty();
    if dry_run {
        println!("dry run: {} not written", tilde(&config::path(home)));
    } else if changed {
        config::save(home, &plan.config)?;
        println!("wrote {} (0600)", tilde(&config::path(home)));
        println!("next: dizzi mcp check, and dizzi mcp login <name> for any that need a login");
    }
    Ok(())
}

/// One line about a server, with header and env names but never values.
fn describe(s: &config::Server) -> String {
    let mut parts = vec![match (&s.command, &s.url) {
        (Some(c), _) => format!(
            "stdio `{c}`{}",
            if s.args.is_empty() {
                String::new()
            } else {
                format!(" + {} args", s.args.len())
            }
        ),
        (_, Some(u)) => format!("http {u}"),
        _ => "?".into(),
    }];
    if !s.env.is_empty() {
        parts.push(format!(
            "env {}",
            s.env.keys().cloned().collect::<Vec<_>>().join(" ")
        ));
    }
    let mut headers: Vec<String> = s.headers.keys().cloned().collect();
    headers.extend(s.env_headers.keys().cloned());
    if s.bearer_token_env_var.is_some() {
        headers.push("Authorization".into());
    }
    if !headers.is_empty() {
        parts.push(format!("headers {} (values hidden)", headers.join(" ")));
    }
    if let Some(h) = &s.secret_header {
        parts.push(format!("saved key in {h}"));
    }
    if s.oauth.is_some() {
        parts.push("oauth".into());
    }
    parts.push(if s.workspaces.is_empty() {
        "everywhere".into()
    } else if s.workspaces.len() == 1 {
        format!("only in {}", s.workspaces[0])
    } else {
        format!("in {} workspaces", s.workspaces.len())
    });
    if !s.enabled {
        parts.push("disabled".into());
    }
    if s.required {
        parts.push("required".into());
    }
    parts.join(" · ")
}

pub fn list_cmd(home: &Path) -> Result<()> {
    let cfg = config::load(home)?;
    if cfg.servers.is_empty() {
        println!(
            "no MCP servers in {}; dizzi mcp import absorbs them from Claude Code and Codex",
            tilde(&config::path(home))
        );
        return Ok(());
    }
    for (n, s) in &cfg.servers {
        let login = match &s.url {
            Some(u) => match oauth::load(home, n)? {
                Some(t) if &t.server_url == u => " · signed in".to_string(),
                Some(_) => " · signed in for another URL".to_string(),
                None => String::new(),
            },
            None => String::new(),
        };
        println!("{n}: {}{login}", describe(s));
    }
    Ok(())
}

pub fn check_cmd(home: &Path, names: Vec<String>) -> Result<bool> {
    let cfg = config::load(home)?;
    for n in &names {
        if !cfg.servers.contains_key(n) {
            bail!("no server {n} in {}", tilde(&config::path(home)));
        }
    }
    let chosen: Vec<(&String, &config::Server)> = cfg
        .servers
        .iter()
        .filter(|(n, s)| {
            if names.is_empty() {
                s.enabled
            } else {
                names.contains(n)
            }
        })
        .collect();
    if chosen.is_empty() {
        println!("no enabled MCP servers to check");
        return Ok(true);
    }
    let results: Vec<(String, Result<Client, String>)> = std::thread::scope(|sc| {
        let hs: Vec<_> = chosen
            .iter()
            .map(|(n, s)| sc.spawn(move || ((*n).clone(), Client::connect(n, s, home, &env_var))))
            .collect();
        hs.into_iter()
            .map(|h| h.join().expect("check thread"))
            .collect()
    });
    let mut ok = true;
    for (n, r) in results {
        match r {
            Ok(c) => {
                let chars: usize = c
                    .tools
                    .iter()
                    .map(|t| {
                        dizzi_loop::mcp::protocol::definition(
                            &dizzi_loop::mcp::protocol::exposed_name(&n, &t.name),
                            &n,
                            t,
                        )
                        .to_string()
                        .len()
                    })
                    .sum();
                let held = if c.held_back > 0 {
                    format!(", {} held back by the config", c.held_back)
                } else {
                    String::new()
                };
                println!(
                    "{n}: ok · protocol {} · {} tools{held} · definitions ~{}k tokens per request",
                    c.era.version(),
                    c.tools.len(),
                    (chars as f64 / 4000.0 * 10.0).round() / 10.0
                );
                let tools: Vec<&str> = c.tools.iter().map(|t| t.name.as_str()).collect();
                println!("  {}", tools.join(" "));
            }
            Err(e) => {
                ok = false;
                println!("{n}: FAILED · {e}");
            }
        }
    }
    Ok(ok)
}

pub fn login_cmd(home: &Path, name: &str, browser: bool) -> Result<()> {
    let cfg = config::load(home)?;
    let s = cfg
        .servers
        .get(name)
        .with_context(|| format!("no server {name} in {}", tilde(&config::path(home))))?;
    let config::Transport::Http { url, headers } = s.resolve(home, name, &env_var)? else {
        bail!(
            "{name} is a stdio server; it takes its credentials from its environment, not a login"
        );
    };
    oauth::login(
        home,
        name,
        &url,
        &headers,
        s.oauth.as_ref(),
        browser,
        &mut |l: &str| println!("{l}"),
    )
}

pub fn logout_cmd(home: &Path, name: &str) -> Result<()> {
    if oauth::logout(home, name)? {
        println!("signed out of {name}");
    } else {
        println!("{name} had no login");
    }
    Ok(())
}
