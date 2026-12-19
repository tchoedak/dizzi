//! `~/.dizzi/mcp.toml`: the MCP servers `dizzi run` connects to. Written by
//! the human or by `dizzi mcp import`, which absorbs servers from Claude
//! Code and Codex. It can hold tokens (headers, env), so it is written 0600
//! and the bash sandbox may not read it. A key entered in /mcp is kept apart
//! from it, in `mcp-<server>.header-key`, and only the header it goes in is
//! named here. The rules here are pure apart from `load`, `save`, the
//! `*_secret` functions and `Server::resolve`.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

pub const FILE: &str = "mcp.toml";
/// Seconds a server gets to start and answer its first request.
pub const DEFAULT_STARTUP_SECS: u64 = 30;
/// Seconds one tool call may run.
pub const DEFAULT_TOOL_SECS: u64 = 120;

const HEAD: &str = "# MCP servers for `dizzi run` (docs/agent-loop.md, \"MCP\").\n# `dizzi mcp import` adds servers from Claude Code and Codex; `dizzi mcp check` connects to them.\n# This file can hold tokens: it is kept 0600 and the bash sandbox cannot read it.\n\n";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub servers: BTreeMap<String, Server>,
}

fn yes() -> bool {
    true
}

fn is_true(b: &bool) -> bool {
    *b
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// One server: `command` (stdio) or `url` (Streamable HTTP), never both.
/// Text fields take `${VAR}` and `${VAR:-default}`, expanded when the server
/// is started, as Claude Code does.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Added to dizzi's own environment, minus its API keys.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Header name to the environment variable its value is read from.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env_headers: BTreeMap<String, String>,
    /// Sent as `Authorization: Bearer $VAR`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bearer_token_env_var: Option<String>,
    /// The header that carries the key saved by /mcp in
    /// `mcp-<server>.header-key` (`Authorization` sends `Bearer <key>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_header: Option<String>,
    /// A pre-registered OAuth client, or a fixed callback port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth: Option<OAuth>,
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub enabled: bool,
    /// `dizzi run` refuses to start without it, instead of going on
    /// without its tools.
    #[serde(default, skip_serializing_if = "is_false")]
    pub required: bool,
    /// Only in these workspaces (Claude Code's local and project scopes);
    /// empty is everywhere.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspaces: Vec<String>,
    /// Only these tools, if given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled_tools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_tools: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_timeout_secs: Option<u64>,
    /// Where `dizzi mcp import` found it. Not read by the client.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub from: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OAuth {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback_port: Option<u16>,
    /// Space-separated, as OAuth sends them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes: Option<String>,
}

/// How a server is reached, its fields expanded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: Option<PathBuf>,
    },
    Http {
        url: String,
        /// Static headers, with `env_headers`, the bearer token and the
        /// saved key resolved.
        headers: BTreeMap<String, String>,
    },
}

impl Server {
    /// Equal apart from where it was found.
    pub fn same_as(&self, o: &Server) -> bool {
        Server {
            from: Vec::new(),
            ..self.clone()
        } == Server {
            from: Vec::new(),
            ..o.clone()
        }
    }

    /// The same server for other workspaces: equal apart from where it
    /// applies and where it was found.
    pub fn same_but_scope(&self, o: &Server) -> bool {
        Server {
            workspaces: Vec::new(),
            ..self.clone()
        }
        .same_as(&Server {
            workspaces: Vec::new(),
            ..o.clone()
        })
    }

    pub fn kind(&self) -> &'static str {
        if self.command.is_some() {
            "stdio"
        } else {
            "http"
        }
    }

    pub fn startup_secs(&self) -> u64 {
        self.startup_timeout_secs.unwrap_or(DEFAULT_STARTUP_SECS)
    }

    pub fn tool_secs(&self) -> u64 {
        self.tool_timeout_secs.unwrap_or(DEFAULT_TOOL_SECS)
    }

    /// Whether it applies in `root` (canonical).
    pub fn applies_in(&self, root: &Path) -> bool {
        self.workspaces.is_empty()
            || self.workspaces.iter().any(|w| {
                let w = Path::new(w);
                root.starts_with(w) || fs::canonicalize(w).is_ok_and(|c| root.starts_with(c))
            })
    }

    /// Whether `tool` is offered, by `enabled_tools` and `disabled_tools`.
    pub fn offers(&self, tool: &str) -> bool {
        self.enabled_tools
            .as_ref()
            .map_or(true, |e| e.iter().any(|t| t == tool))
            && !self.disabled_tools.iter().any(|t| t == tool)
    }

    /// Checks the shape: which transport, and nothing of the other.
    pub fn check(&self) -> Result<()> {
        match (&self.command, &self.url) {
            (Some(_), Some(_)) => bail!("has both command and url"),
            (None, None) => bail!("has neither command nor url"),
            (Some(c), None) if c.trim().is_empty() => bail!("has an empty command"),
            (Some(_), None) => {
                let http = !self.headers.is_empty()
                    || !self.env_headers.is_empty()
                    || self.bearer_token_env_var.is_some()
                    || self.secret_header.is_some()
                    || self.oauth.is_some();
                if http {
                    bail!("is a stdio server with HTTP settings (headers, bearer token, saved key or oauth)");
                }
            }
            (None, Some(u)) => {
                if !(u.starts_with("https://") || u.starts_with("http://")) && !u.starts_with("${")
                {
                    bail!("url must be http:// or https://");
                }
                if !self.args.is_empty() || !self.env.is_empty() || self.cwd.is_some() {
                    bail!("is an HTTP server with stdio settings (args, env or cwd)");
                }
                if let Some(h) = &self.secret_header {
                    if !valid_header(h) {
                        bail!("secret_header must be a header name, such as X-API-Key");
                    }
                    let mut others = self.headers.keys().chain(self.env_headers.keys());
                    let bearer = self.bearer_token_env_var.is_some()
                        && h.eq_ignore_ascii_case("Authorization");
                    if bearer || others.any(|o| o.eq_ignore_ascii_case(h)) {
                        bail!("header {h} has a saved key and another value");
                    }
                }
            }
        }
        Ok(())
    }

    /// The transport, with the saved key read from `home` if it has one.
    pub fn resolve(
        &self,
        home: &Path,
        name: &str,
        var: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Transport> {
        let secret = match &self.secret_header {
            None => None,
            Some(_) => Some(
                load_secret(home, name)?
                    .ok_or_else(|| anyhow!("its saved key is missing; set it again in /mcp"))?,
            ),
        };
        self.transport(var, secret.as_deref())
    }

    /// The transport, `${VAR}` expanded with `var` and `secret` the saved
    /// key for `secret_header`. An unset variable with no default, or a
    /// `secret_header` without a key, is an error, never an empty value.
    pub fn transport(
        &self,
        var: &dyn Fn(&str) -> Option<String>,
        secret: Option<&str>,
    ) -> Result<Transport> {
        self.check()?;
        let x = |s: &str| expand(s, var);
        if let Some(c) = &self.command {
            return Ok(Transport::Stdio {
                command: x(c)?,
                args: self.args.iter().map(|a| x(a)).collect::<Result<_>>()?,
                env: self
                    .env
                    .iter()
                    .map(|(k, v)| Ok((k.clone(), x(v)?)))
                    .collect::<Result<_>>()?,
                cwd: self.cwd.as_deref().map(x).transpose()?.map(PathBuf::from),
            });
        }
        let url = x(self.url.as_deref().unwrap_or_default())?;
        let mut headers: BTreeMap<String, String> = self
            .headers
            .iter()
            .map(|(k, v)| Ok((k.clone(), x(v)?)))
            .collect::<Result<_>>()?;
        for (h, v) in &self.env_headers {
            let value = var(v).filter(|s| !s.is_empty()).ok_or_else(|| {
                anyhow!("env_headers: a header environment variable is unset or empty")
            })?;
            headers.insert(h.clone(), value);
        }
        if let Some(v) = &self.bearer_token_env_var {
            let token = var(v)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("bearer_token_env_var: variable unset or empty; use a variable name, not a token"))?;
            headers.insert("Authorization".into(), format!("Bearer {token}"));
        }
        if let Some(h) = &self.secret_header {
            let key = check_secret(secret.ok_or_else(|| anyhow!("secret_header: no saved key"))?)?;
            let value = if h.eq_ignore_ascii_case("Authorization") {
                format!("Bearer {key}")
            } else {
                key
            };
            headers.insert(h.clone(), value);
        }
        Ok(Transport::Http { url, headers })
    }
}

/// `${VAR}` and `${VAR:-default}` in `s`.
pub fn expand(s: &str, var: &dyn Fn(&str) -> Option<String>) -> Result<String> {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("${") {
        out.push_str(&rest[..i]);
        let after = &rest[i + 2..];
        let end = after
            .find('}')
            .ok_or_else(|| anyhow!("unclosed variable reference in MCP configuration"))?;
        let inner = &after[..end];
        let (name, default) = match inner.split_once(":-") {
            Some((n, d)) => (n, Some(d)),
            None => (inner, None),
        };
        let valid = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid {
            bail!("invalid variable reference in MCP configuration");
        }
        match (var(name).filter(|v| !v.is_empty()), default) {
            (Some(v), _) => out.push_str(&v),
            (None, Some(d)) => out.push_str(d),
            (None, None) => bail!("an MCP environment variable is not set"),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// A header name: letters, digits, `-` and `_`.
pub fn valid_header(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 64
        && h.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// A key as entered: trimmed, a pasted `Bearer ` dropped, one word of
/// printable ASCII. Errors never echo it.
pub fn check_secret(key: &str) -> Result<String> {
    let key = key.trim();
    let key = match key.get(..7) {
        Some(p) if p.eq_ignore_ascii_case("bearer ") => key[7..].trim_start(),
        _ => key,
    };
    if key.is_empty() {
        bail!("the key is empty");
    }
    if !key.chars().all(|c| c.is_ascii_graphic()) {
        bail!("a key is one word of printable characters; paste just the key");
    }
    Ok(key.to_string())
}

/// Where /mcp keeps `server`'s key. The `.` cannot be in a server name, so
/// it never meets an OAuth login file (`mcp-<server>-key`); the `-key` end
/// keeps it from the bash sandbox.
pub fn secret_path(home: &Path, server: &str) -> PathBuf {
    home.join(format!("mcp-{server}.header-key"))
}

/// `server`'s saved key; none if there is no file.
pub fn load_secret(home: &Path, server: &str) -> Result<Option<String>> {
    let p = secret_path(home, server);
    match fs::read_to_string(&p) {
        Ok(t) => Ok(Some(t.trim().to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", p.display())),
    }
}

/// Saves `server`'s key (checked), 0600, replacing the file in one step.
pub fn save_secret(home: &Path, server: &str, key: &str) -> Result<()> {
    let key = check_secret(key)?;
    crate::providers::write_private(&secret_path(home, server), &format!("{key}\n"))
}

/// Deletes `server`'s key. Whether there was one.
pub fn forget_secret(home: &Path, server: &str) -> Result<bool> {
    let p = secret_path(home, server);
    match fs::remove_file(&p) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("delete {}", p.display())),
    }
}

/// A server name usable in a tool name (`mcp__<server>__<tool>`).
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && !name.contains("__")
}

/// `name` made valid: other characters become `-`.
pub fn clean_name(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    while s.contains("--") {
        s = s.replace("--", "-");
    }
    let s: String = s.trim_matches('-').chars().take(32).collect();
    if s.is_empty() {
        "server".into()
    } else {
        s
    }
}

impl Config {
    pub fn parse(text: &str) -> Result<Config> {
        let c: Config = toml::from_str(text)?;
        for (name, s) in &c.servers {
            if !valid_name(name) {
                bail!("server {name:?}: a name is letters, digits, - and single _, at most 32");
            }
            s.check().with_context(|| format!("server {name}"))?;
        }
        Ok(c)
    }

    pub fn render(&self) -> Result<String> {
        Ok(format!("{HEAD}{}", toml::to_string(self)?))
    }

    /// The enabled servers that apply in `root`.
    pub fn active(&self, root: &Path) -> Vec<(&String, &Server)> {
        self.servers
            .iter()
            .filter(|(_, s)| s.enabled && s.applies_in(root))
            .collect()
    }
}

pub fn path(home: &Path) -> PathBuf {
    home.join(FILE)
}

/// The config in `home`; none if the file does not exist. A file that
/// does not parse is an error.
pub fn load(home: &Path) -> Result<Config> {
    let p = path(home);
    match fs::read_to_string(&p) {
        Ok(t) => Config::parse(&t).with_context(|| format!("read {}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(e).with_context(|| format!("read {}", p.display())),
    }
}

/// Writes the config, 0600, replacing the file in one step.
pub fn save(home: &Path, c: &Config) -> Result<()> {
    fs::create_dir_all(home).with_context(|| format!("create {}", home.display()))?;
    let p = path(home);
    let tmp = home.join(format!(".{FILE}.{}", std::process::id()));
    let text = c.render()?;
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("write {}", tmp.display()))?;
    f.write_all(text.as_bytes())
        .and_then(|()| f.sync_all())
        .with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, &p).with_context(|| format!("replace {}", p.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| m.get(k).cloned()
    }

    #[test]
    fn variables_expand_with_defaults_and_an_unset_one_is_an_error() {
        let v = env(&[("HOST", "example.com"), ("EMPTY", "")]);
        assert_eq!(
            expand("https://${HOST}/mcp", &v).unwrap(),
            "https://example.com/mcp"
        );
        assert_eq!(expand("${PORT:-8080}", &v).unwrap(), "8080");
        assert_eq!(expand("${EMPTY:-x}", &v).unwrap(), "x");
        assert_eq!(expand("no vars", &v).unwrap(), "no vars");
        assert!(expand("${MISSING}", &v)
            .unwrap_err()
            .to_string()
            .contains("environment variable is not set"));
        assert!(expand("${HOST", &v).is_err());
        assert!(expand("${a b}", &v).is_err());
    }

    #[test]
    fn a_config_round_trips_and_rejects_bad_shapes() {
        let text = r#"
[servers.docs]
url = "https://docs.example.com/mcp"
bearer_token_env_var = "DOCS_TOKEN"
disabled_tools = ["delete"]

[servers.local]
command = "npx"
args = ["-y", "some-server"]
workspaces = ["/work/repo"]
"#;
        let c = Config::parse(text).unwrap();
        assert_eq!(c.servers.len(), 2);
        assert!(c.servers["docs"].enabled);
        assert_eq!(Config::parse(&c.render().unwrap()).unwrap(), c);
        assert!(!c.servers["docs"].offers("delete"));
        assert!(c.servers["docs"].offers("search"));
        let active: Vec<&String> = c
            .active(Path::new("/elsewhere"))
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(active, vec!["docs"]);
        assert_eq!(c.active(Path::new("/work/repo/sub")).len(), 2);

        for bad in [
            "[servers.x]\ncommand = \"a\"\nurl = \"https://b\"\n",
            "[servers.x]\nargs = [\"a\"]\n",
            "[servers.x]\ncommand = \"a\"\nheaders = { A = \"b\" }\n",
            "[servers.x]\nurl = \"ftp://b\"\n",
            "[servers.\"a b\"]\ncommand = \"a\"\n",
            "[servers.x]\ncommand = \"a\"\nunknown = 1\n",
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_transport_resolves_tokens_from_the_environment_or_fails() {
        let s = Server {
            url: Some("https://${HOST}/mcp".into()),
            headers: BTreeMap::from([("X-Team".into(), "${TEAM:-core}".into())]),
            bearer_token_env_var: Some("TOKEN".into()),
            ..Server::default()
        };
        let token = format!("t-{}", std::process::id());
        let ok = s
            .transport(&env(&[("HOST", "h.example"), ("TOKEN", &token)]), None)
            .unwrap();
        let Transport::Http { url, headers } = ok else {
            panic!("not http")
        };
        assert_eq!(url, "https://h.example/mcp");
        assert_eq!(headers["X-Team"], "core");
        assert_eq!(headers["Authorization"], format!("Bearer {token}"));
        let err = s
            .transport(&env(&[("HOST", "h.example")]), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("bearer_token_env_var") && !err.contains("TOKEN"));
    }

    #[test]
    fn credential_errors_never_echo_configured_input() {
        let input = format!("canary_{}", std::process::id());
        let base = Server {
            url: Some("https://example.invalid/mcp".into()),
            ..Server::default()
        };
        for server in [
            Server {
                bearer_token_env_var: Some(input.clone()),
                ..base.clone()
            },
            Server {
                env_headers: BTreeMap::from([("X-Team".into(), input.clone())]),
                ..base.clone()
            },
            Server {
                headers: BTreeMap::from([("X-Team".into(), format!("${{{input}}}"))]),
                ..base.clone()
            },
            Server {
                headers: BTreeMap::from([("X-Team".into(), format!("${{{input}"))]),
                ..base.clone()
            },
            Server {
                headers: BTreeMap::from([("X-Team".into(), format!("${{{input}!}}"))]),
                ..base
            },
        ] {
            let err = server.transport(&env(&[]), None).unwrap_err();
            assert!(!format!("{err:#}").contains(&input));
        }
    }

    #[test]
    fn a_saved_key_goes_in_its_header_and_is_never_empty_or_echoed() {
        let key = format!("k{}", std::process::id());
        let bearer = Server {
            url: Some("https://h.example/mcp".into()),
            secret_header: Some("Authorization".into()),
            ..Server::default()
        };
        let headers = |s: &Server, k: Option<&str>| match s.transport(&env(&[]), k).unwrap() {
            Transport::Http { headers, .. } => headers,
            Transport::Stdio { .. } => panic!("not http"),
        };
        assert_eq!(
            headers(&bearer, Some(&key))["Authorization"],
            format!("Bearer {key}")
        );
        let pasted = format!("  bearer {key}\n");
        assert_eq!(
            headers(&bearer, Some(&pasted))["Authorization"],
            format!("Bearer {key}")
        );
        let custom = Server {
            secret_header: Some("X-API-Key".into()),
            ..bearer.clone()
        };
        assert_eq!(headers(&custom, Some(&key))["X-API-Key"], key);
        assert!(bearer.transport(&env(&[]), None).is_err());
        assert!(bearer.transport(&env(&[]), Some(" ")).is_err());
        let spaced = format!("{key} {key}");
        let err = format!(
            "{:#}",
            custom.transport(&env(&[]), Some(&spaced)).unwrap_err()
        );
        assert!(!err.contains(&key), "{err}");
    }

    #[test]
    fn a_saved_key_header_is_http_only_and_has_one_value() {
        let http = "[servers.x]\nurl = \"https://b\"\n";
        assert!(Config::parse(&format!("{http}secret_header = \"X-API-Key\"\n")).is_ok());
        for bad in [
            "[servers.x]\ncommand = \"a\"\nsecret_header = \"X-API-Key\"\n".to_string(),
            format!("{http}secret_header = \"X API\"\n"),
            format!("{http}secret_header = \"\"\n"),
            format!("{http}secret_header = \"x-api-key\"\nheaders = {{ X-API-Key = \"v\" }}\n"),
            format!("{http}secret_header = \"X-Org\"\nenv_headers = {{ X-Org = \"ORG\" }}\n"),
            format!("{http}secret_header = \"authorization\"\nbearer_token_env_var = \"T\"\n"),
        ] {
            assert!(Config::parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn saved_keys_are_private_apart_from_logins_and_missing_ones_fail() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let key = format!("k{}", std::process::id());
        // "a-header" and "a" are both valid names: their files must differ.
        assert_ne!(
            secret_path(home, "a"),
            crate::mcp::oauth::key_path(home, "a-header")
        );
        assert!(secret_path(home, "a").to_string_lossy().ends_with("-key"));
        assert_eq!(load_secret(home, "a").unwrap(), None);
        assert!(save_secret(home, "a", "").is_err());
        save_secret(home, "a", &format!("Bearer {key}")).unwrap();
        assert_eq!(
            load_secret(home, "a").unwrap().as_deref(),
            Some(key.as_str())
        );
        let mode = fs::metadata(secret_path(home, "a"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let s = Server {
            url: Some("https://h.example/mcp".into()),
            secret_header: Some("X-API-Key".into()),
            ..Server::default()
        };
        let Transport::Http { headers, .. } = s.resolve(home, "a", &env(&[])).unwrap() else {
            panic!("not http")
        };
        assert_eq!(headers["X-API-Key"], key);
        assert!(forget_secret(home, "a").unwrap());
        assert!(!forget_secret(home, "a").unwrap());
        let err = format!("{:#}", s.resolve(home, "a", &env(&[])).unwrap_err());
        assert!(err.contains("missing") && err.contains("/mcp"), "{err}");
    }

    #[test]
    fn names_are_cleaned_for_tool_names() {
        assert!(valid_name("linear"));
        assert!(!valid_name("a__b"));
        assert!(!valid_name("claude.ai Linear"));
        assert_eq!(clean_name("claude.ai Linear"), "claude-ai-Linear");
        assert_eq!(clean_name("__"), "server");
        assert!(valid_name(&clean_name("x_y.z")));
    }

    #[test]
    fn save_writes_a_private_file_that_loads_back() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()).unwrap(), Config::default());
        let mut c = Config::default();
        c.servers.insert(
            "a".into(),
            Server {
                command: Some("x".into()),
                ..Server::default()
            },
        );
        save(dir.path(), &c).unwrap();
        assert_eq!(load(dir.path()).unwrap(), c);
        let mode = fs::metadata(path(dir.path())).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        fs::write(path(dir.path()), "[servers.a]\nnope = 1\n").unwrap();
        assert!(load(dir.path()).is_err());
    }
}
