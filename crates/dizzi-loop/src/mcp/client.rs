//! One connected MCP server: the era picked, its tools, and calls. The
//! era is found by probing `server/discover` (2026-07-28) and falling back
//! to `initialize` when the probe fails the way an older server fails. A
//! 401 is never taken for an older server: it means a login is needed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

use super::config::{Server, Transport};
use super::oauth;
use super::protocol::{self, Era, Listed, Probe};
use super::transport::{Fail, Http, Stdio, Wire};

/// Pages of `tools/list` read before giving up on a server that never
/// stops paging.
const MAX_PAGES: usize = 100;

pub struct Client {
    pub name: String,
    pub era: Era,
    /// The tools offered (after `enabled_tools` and `disabled_tools`).
    pub tools: Vec<Listed>,
    /// Tools the server lists that the config holds back.
    pub held_back: usize,
    wire: Box<dyn Wire>,
    next: u64,
    tool_timeout: Duration,
    /// (home, url) for an HTTP server signed in with OAuth: a 401 refreshes
    /// the token once and retries.
    oauth: Option<(PathBuf, String)>,
    /// It sends a key saved by /mcp, so a 401 means that key was refused.
    saved_key: bool,
}

fn never() -> bool {
    false
}

/// What to tell the human about a 401.
fn needs_login(name: &str, had_token: bool, saved_key: bool) -> String {
    if saved_key && !had_token {
        "the server refused the saved key; set a new one in /mcp".to_string()
    } else if had_token {
        format!("the server refused the stored login; sign in again: dizzi mcp login {name}")
    } else {
        format!("needs a login: dizzi mcp login {name}")
    }
}

impl Client {
    fn request(
        &mut self,
        method: &str,
        params: Value,
        era: &Era,
        timeout: Duration,
        stop: &dyn Fn() -> bool,
    ) -> Result<Value, Fail> {
        self.next += 1;
        let req = protocol::request(self.next, method, params, era);
        self.wire.call(&req, timeout, stop)
    }

    /// Starts and connects to `s`, and lists its tools. `var` reads the
    /// environment for `${VAR}`. Errors are for the human: what failed and
    /// what to do.
    pub fn connect(
        name: &str,
        s: &Server,
        home: &Path,
        var: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Client, String> {
        let t = s.resolve(home, name, var).map_err(|e| format!("{e:#}"))?;
        let startup = Duration::from_secs(s.startup_secs());
        let mut c = match t {
            Transport::Stdio {
                command,
                args,
                env,
                cwd,
            } => {
                let log = home.join("mcp-logs").join(format!("{name}.log"));
                let spawn = || Stdio::spawn(&command, &args, &env, cwd.as_deref(), &log);
                let mut c =
                    Client::new(name, s, Box::new(spawn().map_err(|e| e.to_string())?), None);
                match c.request("server/discover", json!({}), &Era::Modern, startup, &never) {
                    Ok(r) => match protocol::discovered(&r) {
                        Probe::Modern => c.era = Era::Modern,
                        Probe::Legacy => c.initialize(startup)?,
                        Probe::Fail(why) => return Err(why),
                    },
                    Err(Fail::Rpc { code, .. }) if !protocol::modern_error(code) => {
                        c.initialize(startup)?
                    }
                    // An older server may exit on a method it does not
                    // know: it is started again for the handshake.
                    Err(Fail::Closed(_)) => {
                        c.wire = Box::new(spawn().map_err(|e| e.to_string())?);
                        c.initialize(startup)?;
                    }
                    Err(e) => return Err(format!("server/discover: {e}")),
                }
                c
            }
            Transport::Http { url, headers } => {
                let token = oauth::token(home, name, &url).map_err(|e| format!("{e:#}"))?;
                let had = token.is_some();
                let mut wire = Http::new(&url, headers);
                wire.set_token(token);
                wire.set_era(&Era::Modern);
                let auth = had.then(|| (home.to_path_buf(), name.to_string()));
                let mut c =
                    Client::new(name, s, Box::new(wire), auth.map(|(h, _)| (h, url.clone())));
                let mut probe =
                    c.request("server/discover", json!({}), &Era::Modern, startup, &never);
                if matches!(probe, Err(Fail::Http { status: 401, .. })) && had {
                    if let Ok(t) = oauth::refresh(home, name) {
                        c.wire.set_token(Some(t));
                        probe =
                            c.request("server/discover", json!({}), &Era::Modern, startup, &never);
                    }
                }
                match probe {
                    Ok(r) => match protocol::discovered(&r) {
                        Probe::Modern => c.era = Era::Modern,
                        Probe::Legacy => c.initialize(startup)?,
                        Probe::Fail(why) => return Err(why),
                    },
                    Err(Fail::Http { status: 401, .. }) => {
                        return Err(needs_login(name, had, c.saved_key))
                    }
                    Err(Fail::Http {
                        status: 400 | 404 | 405,
                        rpc_code,
                        ..
                    }) if rpc_code.map_or(true, |c| !protocol::modern_error(c)) => {
                        c.initialize(startup)?
                    }
                    Err(Fail::Rpc { code, .. }) if !protocol::modern_error(code) => {
                        c.initialize(startup)?
                    }
                    Err(e) => return Err(format!("server/discover: {e}")),
                }
                c
            }
        };
        c.list_tools(s, startup)?;
        Ok(c)
    }

    fn new(
        name: &str,
        s: &Server,
        wire: Box<dyn Wire>,
        oauth: Option<(PathBuf, String)>,
    ) -> Client {
        Client {
            name: name.to_string(),
            era: Era::Modern,
            tools: Vec::new(),
            held_back: 0,
            wire,
            next: 0,
            tool_timeout: Duration::from_secs(s.tool_secs()),
            oauth,
            saved_key: s.secret_header.is_some(),
        }
    }

    /// The handshake era: `initialize`, then `notifications/initialized`.
    fn initialize(&mut self, timeout: Duration) -> Result<(), String> {
        let none = Era::Legacy(String::new());
        self.wire.set_era(&none);
        let r = self
            .request(
                "initialize",
                protocol::initialize_params(),
                &none,
                timeout,
                &never,
            )
            .map_err(|e| match e {
                Fail::Http { status: 401, .. } => {
                    needs_login(&self.name, self.oauth.is_some(), self.saved_key)
                }
                e => format!("initialize: {e}"),
            })?;
        self.era = protocol::initialized(&r)?;
        self.wire.set_era(&self.era.clone());
        self.wire
            .notify(&protocol::notification(
                "notifications/initialized",
                json!({}),
            ))
            .map_err(|e| format!("notifications/initialized: {e}"))
    }

    fn list_tools(&mut self, s: &Server, timeout: Duration) -> Result<(), String> {
        let mut cursor: Option<String> = None;
        let mut all = Vec::new();
        for _ in 0..MAX_PAGES {
            let params = cursor.as_ref().map_or(json!({}), |c| json!({"cursor": c}));
            let era = self.era.clone();
            let r = self
                .request("tools/list", params, &era, timeout, &never)
                .map_err(|e| format!("tools/list: {e}"))?;
            let (page, next) = protocol::tools_page(&r)?;
            all.extend(page);
            match next {
                Some(n) => cursor = Some(n),
                None => {
                    let total = all.len();
                    self.tools = all.into_iter().filter(|t| s.offers(&t.name)).collect();
                    self.held_back = total - self.tools.len();
                    let schemas: HashMap<String, Value> = self
                        .tools
                        .iter()
                        .map(|t| (t.name.clone(), t.input_schema.clone()))
                        .collect();
                    self.wire.set_schemas(schemas);
                    return Ok(());
                }
            }
        }
        Err(format!(
            "tools/list went on for more than {MAX_PAGES} pages"
        ))
    }

    /// Calls `tool`; the result as the server sent it.
    pub fn call(
        &mut self,
        tool: &str,
        args: &Value,
        stop: &dyn Fn() -> bool,
    ) -> Result<Value, Fail> {
        let params = json!({"name": tool, "arguments": args});
        let (era, timeout) = (self.era.clone(), self.tool_timeout);
        let r = self.request("tools/call", params.clone(), &era, timeout, stop);
        match (&r, &self.oauth) {
            (Err(Fail::Http { status: 401, .. }), Some((home, _))) => {
                let t =
                    oauth::refresh(home, &self.name).map_err(|e| Fail::Closed(format!("{e:#}")))?;
                self.wire.set_token(Some(t));
                self.request("tools/call", params, &era, timeout, stop)
            }
            _ => r,
        }
    }
}
