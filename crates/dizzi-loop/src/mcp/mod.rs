//! MCP: servers the human configured (`~/.dizzi/mcp.toml`), their tools
//! offered to the model next to dizzi's own (docs/agent-loop.md, "MCP").
//!
//! The tool list is fixed for a session, like the web tools: changing it
//! would drop the session's thinking. A session records the MCP tools it
//! started with, and a resume offers exactly those, connecting the servers
//! again behind them.

pub mod client;
pub mod config;
pub mod import;
pub mod oauth;
pub mod protocol;
pub mod transport;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::tools::{Outcome, MAX_OUTPUT_CHARS};
use client::Client;
use config::Config;
use transport::Fail;

/// A tool as offered to the model, and where it goes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpTool {
    /// What the model calls it: `mcp__<server>__<tool>`.
    pub name: String,
    pub server: String,
    /// The server's own name for it.
    pub tool: String,
    pub definition: Value,
}

/// How one server's start went, for the startup line.
#[derive(Debug, Clone, PartialEq)]
pub struct Started {
    pub server: String,
    /// (protocol version, tools offered, tools held back), or why not.
    pub result: Result<(String, usize, usize), String>,
    pub required: bool,
}

#[derive(Default)]
pub struct Mcp {
    pub tools: Vec<McpTool>,
    clients: BTreeMap<String, Result<Mutex<Client>, String>>,
}

/// The environment, for `${VAR}`.
pub fn env_var(k: &str) -> Option<String> {
    std::env::var(k).ok()
}

impl Mcp {
    /// No servers.
    pub fn none() -> Mcp {
        Mcp::default()
    }

    fn connect_all(
        servers: Vec<(&String, &config::Server)>,
        home: &Path,
        var: &(dyn Fn(&str) -> Option<String> + Sync),
    ) -> Vec<(String, bool, Result<Client, String>)> {
        std::thread::scope(|s| {
            let handles: Vec<_> = servers
                .into_iter()
                .map(|(name, srv)| {
                    s.spawn(move || {
                        (
                            name.clone(),
                            srv.required,
                            Client::connect(name, srv, home, var),
                        )
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| {
                        (
                            String::new(),
                            false,
                            Err("the connection thread panicked".into()),
                        )
                    })
                })
                .collect()
        })
    }

    /// Connects to every enabled server that applies in `root`, at once.
    /// A server that fails is left out and named in what is returned; the
    /// caller refuses to start if a `required` one did.
    pub fn start(
        cfg: &Config,
        home: &Path,
        root: &Path,
        var: &(dyn Fn(&str) -> Option<String> + Sync),
    ) -> (Mcp, Vec<Started>) {
        let mut mcp = Mcp::none();
        let mut started = Vec::new();
        for (name, required, r) in Mcp::connect_all(cfg.active(root), home, var) {
            let result = match &r {
                Ok(c) => {
                    let mut offered = 0;
                    for t in &c.tools {
                        let exposed = protocol::exposed_name(&name, &t.name);
                        if mcp.tools.iter().any(|x| x.name == exposed) {
                            // Two names that clean to the same one: the
                            // first is kept, and the startup line says so.
                            continue;
                        }
                        offered += 1;
                        mcp.tools.push(McpTool {
                            definition: protocol::definition(&exposed, &name, t),
                            name: exposed,
                            server: name.clone(),
                            tool: t.name.clone(),
                        });
                    }
                    let clashed = c.tools.len() - offered;
                    Ok((c.era.version().to_string(), offered, c.held_back + clashed))
                }
                Err(e) => Err(e.clone()),
            };
            started.push(Started {
                server: name.clone(),
                result,
                required,
            });
            mcp.clients.insert(name, r.map(Mutex::new));
        }
        (mcp, started)
    }

    /// A resumed session: exactly the tools it recorded, with their servers
    /// connected again. A server that is gone or fails makes its calls fail
    /// with the reason; the tool list does not change.
    pub fn resume(
        recorded: Vec<McpTool>,
        cfg: &Config,
        home: &Path,
        var: &(dyn Fn(&str) -> Option<String> + Sync),
    ) -> (Mcp, Vec<Started>) {
        let wanted: Vec<String> = {
            let mut w: Vec<String> = recorded.iter().map(|t| t.server.clone()).collect();
            w.dedup();
            w.sort();
            w.dedup();
            w
        };
        let mut missing = Vec::new();
        let servers: Vec<(&String, &config::Server)> = wanted
            .iter()
            .filter_map(|w| match cfg.servers.get_key_value(w) {
                Some(kv) => Some(kv),
                None => {
                    missing.push(w.clone());
                    None
                }
            })
            .collect();
        let mut mcp = Mcp {
            tools: recorded,
            clients: BTreeMap::new(),
        };
        let mut started = Vec::new();
        for (name, required, r) in Mcp::connect_all(servers, home, var) {
            let count = mcp.tools.iter().filter(|t| t.server == name).count();
            started.push(Started {
                server: name.clone(),
                result: r
                    .as_ref()
                    .map(|c| (c.era.version().to_string(), count, 0))
                    .map_err(Clone::clone),
                required,
            });
            mcp.clients.insert(name, r.map(Mutex::new));
        }
        for m in missing {
            let why = format!("{m} is no longer in mcp.toml");
            started.push(Started {
                server: m.clone(),
                result: Err(why.clone()),
                required: false,
            });
            mcp.clients.insert(m, Err(why));
        }
        (mcp, started)
    }

    pub fn definitions(&self) -> Vec<Value> {
        self.tools.iter().map(|t| t.definition.clone()).collect()
    }

    pub fn owns(&self, name: &str) -> bool {
        self.tools.iter().any(|t| t.name == name)
    }

    /// The system prompt's note on the MCP tools, if there are any.
    pub fn prompt_note(&self) -> Option<String> {
        if self.tools.is_empty() {
            return None;
        }
        let mut by: BTreeMap<&str, usize> = BTreeMap::new();
        for t in &self.tools {
            *by.entry(&t.server).or_default() += 1;
        }
        let list: Vec<String> = by.iter().map(|(s, n)| format!("{s} ({n})")).collect();
        Some(format!(
            "You also have tools from MCP servers the human configured, named mcp__<server>__<tool>: {}. They run outside the sandbox and act on the servers' own systems, not only the workspace.",
            list.join(", ")
        ))
    }

    /// Runs a call to one of the MCP tools.
    pub fn call(&self, name: &str, input: &Value, stop: &dyn Fn() -> bool) -> Outcome {
        let out = |content: String, is_error: bool| Outcome {
            content,
            is_error,
            exit_code: None,
            timed_out: false,
            interrupted: false,
            background: Vec::new(),
            host_tool: name.to_string(),
            host_input: input.clone(),
        };
        let Some(t) = self.tools.iter().find(|t| t.name == name) else {
            return out(format!("unknown tool {name}"), true);
        };
        let args = match input {
            Value::Object(_) => input.clone(),
            Value::Null => json!({}),
            other => {
                let raw: String = other.to_string().chars().take(200).collect();
                return out(
                    format!("not run: the call's arguments are not a JSON object: {raw}"),
                    true,
                );
            }
        };
        let client = match self.clients.get(&t.server) {
            Some(Ok(c)) => c,
            Some(Err(why)) => {
                return out(
                    format!(
                        "not run: the MCP server {} is not connected: {why}",
                        t.server
                    ),
                    true,
                )
            }
            None => {
                return out(
                    format!("not run: the MCP server {} is not connected", t.server),
                    true,
                )
            }
        };
        let Ok(mut c) = client.lock() else {
            return out(
                format!("not run: the connection to {} is broken", t.server),
                true,
            );
        };
        match c.call(&t.tool, &args, stop) {
            Ok(result) => {
                let (text, is_error) = protocol::render_result(&result);
                out(head(&text), is_error)
            }
            Err(Fail::Interrupted) => out(
                "[not finished: the human interrupted the turn]".into(),
                true,
            ),
            Err(e) => out(format!("the MCP server {} failed: {e}", t.server), true),
        }
    }
}

/// The start of `s`, at most `MAX_OUTPUT_CHARS` characters: a tool's
/// result usually leads with what matters (unlike a command's output).
fn head(s: &str) -> String {
    let n = s.chars().count();
    if n <= MAX_OUTPUT_CHARS {
        return s.to_string();
    }
    let kept: String = s.chars().take(MAX_OUTPUT_CHARS).collect();
    format!("{kept}\n[... {} more characters cut]", n - MAX_OUTPUT_CHARS)
}

#[cfg(test)]
mod tests;
