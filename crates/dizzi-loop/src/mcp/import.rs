//! `dizzi mcp import`: MCP servers absorbed from Claude Code and Codex
//! configs. Pure: the caller reads the files and passes their contents.
//! Nothing a source says is dropped silently: a setting dizzi does not
//! carry over is named in `ignored`, and a server it cannot run is kept
//! with its reason in `problem`.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use super::config::{clean_name, Config, OAuth, Server};

/// A server found in a source.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    /// Cleaned for dizzi (`config::valid_name`).
    pub name: String,
    /// `None` when dizzi cannot run it; `problem` says why.
    pub server: Option<Server>,
    pub problem: Option<String>,
    /// Where it was found, with its scope: `~/.claude.json (user)`.
    pub origin: String,
    /// Settings not carried over, each with why.
    pub ignored: Vec<String>,
}

fn found(name: &str, origin: String, r: Result<(Server, Vec<String>), String>) -> Found {
    match r {
        Ok((mut s, ignored)) => {
            s.from = vec![origin.clone()];
            Found {
                name: clean_name(name),
                server: Some(s),
                problem: None,
                origin,
                ignored,
            }
        }
        Err(why) => Found {
            name: clean_name(name),
            server: None,
            problem: Some(why),
            origin,
            ignored: Vec::new(),
        },
    }
}

fn strings(v: &Value, key: &str) -> Result<Vec<String>, String> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| {
                x.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| format!("{key} has a value that is not text"))
            })
            .collect(),
        Some(_) => Err(format!("{key} is not a list")),
    }
}

fn table(v: &Value, key: &str) -> Result<BTreeMap<String, String>, String> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(Value::Object(m)) => m
            .iter()
            .map(|(k, x)| match x {
                Value::String(s) => Ok((k.clone(), s.clone())),
                Value::Number(n) => Ok((k.clone(), n.to_string())),
                Value::Bool(b) => Ok((k.clone(), b.to_string())),
                _ => Err(format!("{key}.{k} is not text")),
            })
            .collect(),
        Some(_) => Err(format!("{key} is not a table")),
    }
}

fn text(v: &Value, key: &str) -> Result<Option<String>, String> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("{key} is not text")),
    }
}

fn secs(v: &Value, key: &str, per_sec: f64) -> Result<Option<u64>, String> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(x) => x
            .as_f64()
            .filter(|n| *n >= 0.0)
            .map(|n| Some((n / per_sec).ceil().max(1.0) as u64))
            .ok_or_else(|| format!("{key} is not a number")),
    }
}

/// One Claude Code `mcpServers` entry.
pub fn claude_entry(v: &Value) -> Result<(Server, Vec<String>), String> {
    let Some(obj) = v.as_object() else {
        return Err("the entry is not an object".into());
    };
    let kind = text(v, "type")?;
    let mut s = Server {
        enabled: true,
        ..Server::default()
    };
    let mut ignored = Vec::new();
    match kind.as_deref() {
        None | Some("stdio") if obj.contains_key("command") => {
            s.command = text(v, "command")?;
            s.args = strings(v, "args")?;
            s.env = table(v, "env")?;
        }
        Some("http") | Some("streamable-http") | None if obj.contains_key("url") => {
            s.url = text(v, "url")?;
            s.headers = table(v, "headers")?;
            if obj.contains_key("headersHelper") {
                return Err(
                    "headersHelper (a command that writes the headers) is not supported yet".into(),
                );
            }
            if let Some(o) = v.get("oauth") {
                let port = match o.get("callbackPort") {
                    None | Some(Value::Null) => None,
                    Some(p) => Some(
                        p.as_u64()
                            .and_then(|p| u16::try_from(p).ok())
                            .ok_or("oauth.callbackPort is not a port")?,
                    ),
                };
                let scopes = match o.get("scopes") {
                    Some(Value::Array(_)) => Some(strings(o, "scopes")?.join(" ")),
                    _ => text(o, "scopes")?,
                };
                s.oauth = Some(OAuth {
                    client_id: text(o, "clientId")?,
                    callback_port: port,
                    scopes,
                });
                if o.get("authServerMetadataUrl").is_some() {
                    ignored.push("oauth.authServerMetadataUrl: dizzi finds the authorization server from the server itself".into());
                }
            }
        }
        Some("sse") => return Err(
            "the HTTP+SSE transport (type sse), deprecated since MCP 2025-03-26, is not supported"
                .into(),
        ),
        Some(t) => return Err(format!("transport {t:?} is not supported")),
        None => return Err("has neither command nor url".into()),
    }
    if let Some(ms) = secs(v, "timeout", 1000.0)? {
        s.tool_timeout_secs = Some(ms);
    }
    for k in obj.keys() {
        let known = [
            "type", "command", "args", "env", "url", "headers", "oauth", "timeout",
        ];
        if k == "alwaysLoad" {
            ignored.push("alwaysLoad: dizzi loads every server's tools at the start".into());
        } else if !known.contains(&k.as_str()) {
            ignored.push(format!("{k}: not a setting dizzi knows"));
        }
    }
    s.check().map_err(|e| e.to_string())?;
    Ok((s, ignored))
}

/// One Codex `[mcp_servers.<name>]` table, as JSON.
pub fn codex_entry(v: &Value) -> Result<(Server, Vec<String>), String> {
    let Some(obj) = v.as_object() else {
        return Err("the entry is not a table".into());
    };
    let mut ignored = Vec::new();
    if obj.contains_key("http_headers_helper") {
        return Err(
            "http_headers_helper (a command that writes the headers) is not supported yet".into(),
        );
    }
    let mut s = Server {
        command: text(v, "command")?,
        args: strings(v, "args")?,
        env: table(v, "env")?,
        cwd: text(v, "cwd")?,
        url: text(v, "url")?,
        headers: table(v, "http_headers")?,
        env_headers: table(v, "env_http_headers")?,
        bearer_token_env_var: text(v, "bearer_token_env_var")?,
        enabled: v.get("enabled").and_then(Value::as_bool).unwrap_or(true),
        required: v.get("required").and_then(Value::as_bool).unwrap_or(false),
        enabled_tools: match v.get("enabled_tools") {
            None | Some(Value::Null) => None,
            Some(_) => Some(strings(v, "enabled_tools")?),
        },
        disabled_tools: strings(v, "disabled_tools")?,
        startup_timeout_secs: match secs(v, "startup_timeout_sec", 1.0)? {
            Some(s) => Some(s),
            None => secs(v, "startup_timeout_ms", 1000.0)?,
        },
        tool_timeout_secs: secs(v, "tool_timeout_sec", 1.0)?,
        ..Server::default()
    };
    if let Some(t) = text(v, "bearer_token")? {
        s.headers
            .insert("Authorization".into(), format!("Bearer {t}"));
    }
    let scopes = strings(v, "scopes")?;
    let port = v
        .get("oauth")
        .and_then(|o| o.get("callback_port"))
        .map(|p| {
            p.as_u64()
                .and_then(|p| u16::try_from(p).ok())
                .ok_or("oauth.callback_port is not a port")
        })
        .transpose()?;
    let client_id = v
        .get("oauth")
        .map(|o| text(o, "client_id"))
        .transpose()?
        .flatten();
    if !scopes.is_empty() || port.is_some() || client_id.is_some() {
        s.oauth = Some(OAuth {
            client_id,
            callback_port: port,
            scopes: (!scopes.is_empty()).then(|| scopes.join(" ")),
        });
    }
    let known = [
        "command",
        "args",
        "env",
        "cwd",
        "url",
        "http_headers",
        "env_http_headers",
        "bearer_token_env_var",
        "bearer_token",
        "enabled",
        "required",
        "enabled_tools",
        "disabled_tools",
        "startup_timeout_sec",
        "startup_timeout_ms",
        "tool_timeout_sec",
        "scopes",
        "oauth",
    ];
    for k in obj.keys() {
        if k == "env_vars" {
            ignored.push(
                "env_vars: not needed, dizzi passes its whole environment to stdio servers".into(),
            );
        } else if !known.contains(&k.as_str()) {
            ignored.push(format!("{k}: not a setting dizzi knows"));
        }
    }
    s.check().map_err(|e| e.to_string())?;
    Ok((s, ignored))
}

fn servers_of(v: &Value) -> Option<&Map<String, Value>> {
    v.get("mcpServers").and_then(Value::as_object)
}

/// A Claude Code `.claude.json`: user-scoped servers at the top, and each
/// project's local servers, which apply only in that project. A local
/// server the project disabled comes in disabled.
pub fn claude_json(label: &str, v: &Value) -> Vec<Found> {
    let mut out = Vec::new();
    for (name, e) in servers_of(v).into_iter().flatten() {
        out.push(found(name, format!("{label} (user)"), claude_entry(e)));
    }
    for (path, p) in v
        .get("projects")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        let disabled = strings(p, "disabledMcpServers").unwrap_or_default();
        for (name, e) in servers_of(p).into_iter().flatten() {
            let mut f = found(
                name,
                format!("{label} (local: {path})"),
                claude_entry(e).map(|(mut s, i)| {
                    s.workspaces = vec![path.clone()];
                    s.enabled = !disabled.contains(name);
                    (s, i)
                }),
            );
            if let Some(s) = &mut f.server {
                s.workspaces = vec![path.clone()];
            }
            out.push(f);
        }
    }
    out
}

/// Projects in a `.claude.json` with approved `.mcp.json` servers:
/// (project path, the approved names, or `None` for all).
pub fn approved_project_files(v: &Value) -> Vec<(String, Option<Vec<String>>)> {
    v.get("projects")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(path, p)| {
            if p.get("enableAllProjectMcpServers") == Some(&Value::Bool(true)) {
                return Some((path.clone(), None));
            }
            let names = strings(p, "enabledMcpjsonServers").unwrap_or_default();
            (!names.is_empty()).then(|| (path.clone(), Some(names)))
        })
        .collect()
}

/// A project's `.mcp.json` (Claude Code's project scope): the servers
/// Claude Code was allowed to start there, scoped to that project.
pub fn claude_project_file(
    label: &str,
    project: &str,
    approved: Option<&[String]>,
    v: &Value,
) -> Vec<Found> {
    servers_of(v)
        .into_iter()
        .flatten()
        .filter(|(name, _)| approved.map_or(true, |a| a.contains(name)))
        .map(|(name, e)| {
            let mut f = found(
                name,
                format!("{label} (project: {project})"),
                claude_entry(e),
            );
            if let Some(s) = &mut f.server {
                s.workspaces = vec![project.to_string()];
            }
            f
        })
        .collect()
}

/// A Claude Code `settings.json`'s `mcpServers`, user-scoped.
pub fn claude_settings(label: &str, v: &Value) -> Vec<Found> {
    servers_of(v)
        .into_iter()
        .flatten()
        .map(|(name, e)| found(name, format!("{label} (user)"), claude_entry(e)))
        .collect()
}

/// A Codex `config.toml`, as JSON.
pub fn codex_config(label: &str, v: &Value) -> Vec<Found> {
    v.get("mcp_servers")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(name, e)| found(name, format!("{label} (user)"), codex_entry(e)))
        .collect()
}

/// A Codex `config.toml` from its text.
pub fn codex_config_text(label: &str, text: &str) -> Result<Vec<Found>, String> {
    let v: toml::Value = toml::from_str(text).map_err(|e| format!("parse {label}: {e}"))?;
    let v = serde_json::to_value(v).map_err(|e| format!("{label}: {e}"))?;
    Ok(codex_config(label, &v))
}

/// What an import does to the config.
#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    pub config: Config,
    pub added: Vec<String>,
    /// Already there; or there for fewer workspaces, now widened.
    pub unchanged: Vec<String>,
    pub widened: Vec<String>,
    /// (name, why it was not imported).
    pub skipped: Vec<(String, String)>,
}

/// Merges `found` into `existing`. The same server found in several
/// places becomes one entry (its workspaces joined; one that applies
/// everywhere wins). A different server under a taken name is skipped with
/// both origins named, never overwritten. `only` limits it to these names.
pub fn plan(existing: &Config, found: &[Found], only: &[String]) -> Plan {
    let mut p = Plan {
        config: existing.clone(),
        ..Plan::default()
    };
    for n in only {
        if !found.iter().any(|f| &f.name == n) {
            p.skipped
                .push((n.clone(), "not found in any source".into()));
        }
    }
    let mut merged: BTreeMap<String, Server> = BTreeMap::new();
    for f in found {
        if !only.is_empty() && !only.contains(&f.name) {
            continue;
        }
        let Some(s) = &f.server else {
            p.skipped.push((
                f.name.clone(),
                format!(
                    "{} (in {})",
                    f.problem.as_deref().unwrap_or("cannot run"),
                    f.origin
                ),
            ));
            continue;
        };
        match merged.get_mut(&f.name) {
            None => {
                merged.insert(f.name.clone(), s.clone());
            }
            Some(m) if m.same_but_scope(s) => {
                widen(m, s);
                m.from.extend(s.from.iter().cloned());
            }
            Some(m) => p.skipped.push((
                f.name.clone(),
                format!(
                    "the one in {} differs from the one kept (from {}); edit mcp.toml to use it instead",
                    f.origin,
                    m.from.join(", ")
                ),
            )),
        }
    }
    for (name, s) in merged {
        match p.config.servers.get_mut(&name) {
            None => {
                p.config.servers.insert(name.clone(), s);
                p.added.push(name);
            }
            Some(e) if e.same_but_scope(&s) => {
                let before = e.workspaces.clone();
                widen(e, &s);
                if e.workspaces == before {
                    p.unchanged.push(name);
                } else {
                    for f in s.from {
                        if !e.from.contains(&f) {
                            e.from.push(f);
                        }
                    }
                    p.widened.push(name);
                }
            }
            Some(_) => p.skipped.push((
                name,
                "mcp.toml already has a different server by this name; left as it is".into(),
            )),
        }
    }
    p
}

/// `m` made to apply wherever `s` does too.
fn widen(m: &mut Server, s: &Server) {
    if m.workspaces.is_empty() || s.workspaces.is_empty() {
        m.workspaces.clear();
        return;
    }
    for w in &s.workspaces {
        if !m.workspaces.contains(w) {
            m.workspaces.push(w.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn claude_entries_come_in_with_their_scopes() {
        let v = json!({
            "mcpServers": {
                "files": {"type": "stdio", "command": "npx", "args": ["-y", "fs"], "env": {"A": "1"}},
                "docs": {"type": "http", "url": "https://docs.example/mcp", "alwaysLoad": true},
                "old": {"type": "sse", "url": "https://old.example/sse"}
            },
            "projects": {
                "/w/one": {"mcpServers": {"tracker": {"type": "http", "url": "https://t.example/mcp",
                    "oauth": {"clientId": "abc", "callbackPort": 8123}}},
                    "disabledMcpServers": ["tracker"]},
                "/w/two": {"mcpServers": {"tracker": {"type": "http", "url": "https://t.example/mcp",
                    "oauth": {"clientId": "abc", "callbackPort": 8123}}}}
            }
        });
        let f = claude_json("~/.claude.json", &v);
        let by = |n: &str| f.iter().filter(|x| x.name == n).collect::<Vec<_>>();
        let files = by("files")[0].server.as_ref().unwrap();
        assert_eq!(files.command.as_deref(), Some("npx"));
        assert_eq!(files.env["A"], "1");
        assert!(files.workspaces.is_empty());
        assert_eq!(by("docs")[0].ignored.len(), 1);
        assert!(by("old")[0].problem.as_ref().unwrap().contains("HTTP+SSE"));
        let t = by("tracker");
        assert_eq!(t.len(), 2);
        let one = t[0].server.as_ref().unwrap();
        assert_eq!(one.workspaces, vec!["/w/one"]);
        assert!(!one.enabled, "the project disabled it");
        assert_eq!(one.oauth.as_ref().unwrap().callback_port, Some(8123));
        assert!(t[0].origin.contains("local: /w/one"));
    }

    #[test]
    fn codex_entries_map_their_fields() {
        let v: Value = serde_json::to_value(
            toml::from_str::<toml::Value>(
                r#"
[mcp_servers.search]
command = "uvx"
args = ["search-mcp"]
env_vars = ["PATH"]
startup_timeout_sec = 20
tool_timeout_sec = 90.5
enabled = false
disabled_tools = ["drop"]

[mcp_servers.remote]
url = "https://r.example/mcp"
bearer_token_env_var = "R_TOKEN"
env_http_headers = { "X-Org" = "R_ORG" }
scopes = ["read", "write"]
odd = 1

[mcp_servers.helper]
url = "https://h.example/mcp"
http_headers_helper = "get-headers"
"#,
            )
            .unwrap(),
        )
        .unwrap();
        let f = codex_config("~/.codex/config.toml", &v);
        let get = |n: &str| f.iter().find(|x| x.name == n).unwrap();
        let s = get("search").server.as_ref().unwrap();
        assert_eq!(
            (s.startup_timeout_secs, s.tool_timeout_secs, s.enabled),
            (Some(20), Some(91), false)
        );
        assert!(get("search").ignored[0].starts_with("env_vars"));
        let r = get("remote").server.as_ref().unwrap();
        assert_eq!(r.bearer_token_env_var.as_deref(), Some("R_TOKEN"));
        assert_eq!(r.env_headers["X-Org"], "R_ORG");
        assert_eq!(
            r.oauth.as_ref().unwrap().scopes.as_deref(),
            Some("read write")
        );
        assert_eq!(
            get("remote").ignored,
            vec!["odd: not a setting dizzi knows"]
        );
        assert!(get("helper").problem.is_some());
    }

    #[test]
    fn approved_project_files_are_read_with_their_scope() {
        let v = json!({"projects": {
            "/w/a": {"enabledMcpjsonServers": ["x"]},
            "/w/b": {"enableAllProjectMcpServers": true},
            "/w/c": {}
        }});
        let a = approved_project_files(&v);
        assert_eq!(a.len(), 2);
        let file = json!({"mcpServers": {"x": {"command": "x"}, "y": {"command": "y"}}});
        let names = vec!["x".to_string()];
        let f = claude_project_file("~/.claude.json", "/w/a", Some(&names), &file);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].server.as_ref().unwrap().workspaces, vec!["/w/a"]);
        assert_eq!(claude_project_file("l", "/w/b", None, &file).len(), 2);
    }

    fn http(url: &str, ws: &[&str], from: &str) -> Found {
        found(
            "t",
            from.into(),
            Ok((
                Server {
                    url: Some(url.into()),
                    enabled: true,
                    workspaces: ws.iter().map(|s| s.to_string()).collect(),
                    ..Server::default()
                },
                vec![],
            )),
        )
    }

    #[test]
    fn a_plan_joins_scopes_skips_conflicts_and_never_overwrites() {
        let f = vec![
            http("https://t/mcp", &["/a"], "p1"),
            http("https://t/mcp", &["/b"], "p2"),
            http("https://other/mcp", &[], "p3"),
        ];
        let p = plan(&Config::default(), &f, &[]);
        assert_eq!(p.added, vec!["t"]);
        let t = &p.config.servers["t"];
        assert_eq!(t.workspaces, vec!["/a", "/b"]);
        assert_eq!(t.from, vec!["p1", "p2"]);
        assert!(
            p.skipped[0]
                .1
                .contains("the one in p3 differs from the one kept (from p1, p2)"),
            "{:?}",
            p.skipped
        );

        // Again: nothing changes. A user-scoped copy widens it to everywhere.
        let again = plan(&p.config, &f[..2], &[]);
        assert_eq!(again.unchanged, vec!["t"]);
        let wide = plan(&p.config, &[http("https://t/mcp", &[], "p4")], &[]);
        assert_eq!(wide.widened, vec!["t"]);
        assert!(wide.config.servers["t"].workspaces.is_empty());
        let clash = plan(&p.config, &[http("https://x/mcp", &[], "p5")], &[]);
        assert_eq!(clash.config, p.config);
        assert!(clash.skipped[0]
            .1
            .contains("already has a different server"));

        let only = plan(&Config::default(), &f, &["nope".to_string()]);
        assert!(only.added.is_empty());
        assert_eq!(only.skipped[0].0, "nope");
    }
}
