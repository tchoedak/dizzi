//! OAuth for HTTP MCP servers (MCP authorization, 2026-07-28): find the
//! authorization server from the MCP server (a 401's `resource_metadata`,
//! else the well-known URLs), register as a public client (or use a
//! pre-registered id), and sign in through the browser with PKCE, the
//! `resource` parameter and `iss` checked. Tokens are kept in
//! `~/.dizzi/mcp-<server>-key` (0600), which the bash sandbox cannot read,
//! keyed by the issuer that granted them.
//!
//! The URL and parameter rules are pure functions; the rest is IO.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::config::OAuth;
use super::protocol::{self, Era};

/// How long a login waits for the browser.
const LOGIN_WAIT: Duration = Duration::from_secs(300);
/// A token this close to expiring is refreshed before it is sent.
const EARLY_SECS: u64 = 60;

/// What a login leaves for later sessions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stored {
    /// The MCP server URL it was granted for; a changed URL needs a new
    /// login.
    pub server_url: String,
    pub resource: String,
    pub issuer: String,
    pub token_endpoint: String,
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    /// Seconds since the epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

pub fn key_path(home: &Path, server: &str) -> PathBuf {
    home.join(format!("mcp-{server}-key"))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub fn load(home: &Path, server: &str) -> Result<Option<Stored>> {
    let p = key_path(home, server);
    match fs::read_to_string(&p) {
        Ok(t) => serde_json::from_str(&t)
            .map(Some)
            .with_context(|| format!("read {}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", p.display())),
    }
}

fn save(home: &Path, server: &str, s: &Stored) -> Result<()> {
    fs::create_dir_all(home)?;
    let p = key_path(home, server);
    let tmp = home.join(format!(".mcp-{server}-key.{}", std::process::id()));
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("write {}", tmp.display()))?;
    f.write_all(serde_json::to_string_pretty(s)?.as_bytes())?;
    f.sync_all()?;
    fs::rename(&tmp, &p).with_context(|| format!("replace {}", p.display()))
}

/// Forgets a login. Whether there was one.
pub fn logout(home: &Path, server: &str) -> Result<bool> {
    match fs::remove_file(key_path(home, server)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// A parameter of a `WWW-Authenticate: Bearer ...` challenge.
pub fn challenge_param(header: &str, key: &str) -> Option<String> {
    let mut rest = header.trim();
    rest = rest.strip_prefix("Bearer").unwrap_or(rest);
    while !rest.is_empty() {
        rest = rest.trim_start_matches([' ', ',']);
        let (k, after) = rest.split_once('=')?;
        let after = after.trim_start();
        let (v, next) = if let Some(q) = after.strip_prefix('"') {
            let end = q.find('"')?;
            (&q[..end], &q[end + 1..])
        } else {
            let end = after.find(',').unwrap_or(after.len());
            (&after[..end], &after[end..])
        };
        if k.trim().eq_ignore_ascii_case(key) {
            return Some(v.to_string());
        }
        rest = next;
    }
    None
}

fn split(url: &str) -> Result<(String, String)> {
    let u = url::Url::parse(url).with_context(|| format!("{url} is not a URL"))?;
    let origin = u.origin().ascii_serialization();
    let path = u.path().trim_end_matches('/').to_string();
    Ok((origin, path))
}

/// Where the protected resource metadata may be, in the order to try:
/// with the endpoint's path, then at the root.
pub fn resource_metadata_urls(server_url: &str) -> Result<Vec<String>> {
    let (origin, path) = split(server_url)?;
    let root = format!("{origin}/.well-known/oauth-protected-resource");
    Ok(if path.is_empty() {
        vec![root]
    } else {
        vec![format!("{root}{path}"), root]
    })
}

/// Where an issuer's metadata may be, in the order to try (RFC 8414 and
/// OpenID Connect Discovery, with path insertion for an issuer with a
/// path).
pub fn issuer_metadata_urls(issuer: &str) -> Result<Vec<String>> {
    let (origin, path) = split(issuer)?;
    Ok(if path.is_empty() {
        vec![
            format!("{origin}/.well-known/oauth-authorization-server"),
            format!("{origin}/.well-known/openid-configuration"),
        ]
    } else {
        vec![
            format!("{origin}/.well-known/oauth-authorization-server{path}"),
            format!("{origin}/.well-known/openid-configuration{path}"),
            format!("{origin}{path}/.well-known/openid-configuration"),
        ]
    })
}

/// Whether a metadata document's `resource` may be used for `server_url`:
/// the same origin, and the server's path at or under it. Anything else
/// could be another server's metadata (RFC 9728 section 3.3).
pub fn resource_matches(resource: &str, server_url: &str) -> bool {
    match (split(resource), split(server_url)) {
        (Ok((ro, rp)), Ok((so, sp))) => {
            ro == so && (rp.is_empty() || sp == rp || sp.starts_with(&format!("{rp}/")))
        }
        _ => false,
    }
}

fn b64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// The S256 challenge for a PKCE verifier.
pub fn pkce_challenge(verifier: &str) -> String {
    b64url(ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes()).as_ref())
}

pub(crate) fn random() -> Result<String> {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 32];
    ring::rand::SystemRandom::new()
        .fill(&mut b)
        .map_err(|_| anyhow!("no secure random numbers"))?;
    Ok(b64url(&b))
}

/// The scopes to ask for: configured ones, else the challenge's, else
/// everything the resource lists, else none.
pub fn scopes(configured: Option<&str>, challenged: Option<&str>, prm: &Value) -> Option<String> {
    configured.or(challenged).map(str::to_string).or_else(|| {
        let all: Vec<&str> = prm["scopes_supported"]
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        (!all.is_empty()).then(|| all.join(" "))
    })
}

/// The browser's return to the callback: its code, once `state` and
/// `iss` check out (RFC 9207 as MCP applies it: a present `iss` must
/// match; an absent one is refused only where the server promised it).
pub fn check_callback(
    query: &[(String, String)],
    state: &str,
    issuer: &str,
    iss_promised: bool,
) -> Result<String> {
    let get = |k: &str| query.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    if get("state") != Some(state) {
        bail!("the sign-in came back with a different state; not using it");
    }
    match get("iss") {
        Some(i) if i != issuer => {
            bail!("the sign-in came back from issuer {i:?}, not {issuer:?}; not using it")
        }
        None if iss_promised => {
            bail!("the authorization server promised to say who it is (iss) and did not")
        }
        _ => {}
    }
    if let Some(e) = get("error") {
        bail!(
            "the authorization server refused: {e}{}",
            get("error_description").map_or(String::new(), |d| format!(" ({d})"))
        );
    }
    get("code")
        .filter(|c| !c.is_empty())
        .map(str::to_string)
        .ok_or_else(|| anyhow!("the sign-in came back without a code"))
}

/// Where a login goes and with what.
#[derive(Debug, Clone)]
pub struct Discovery {
    pub resource: String,
    pub issuer: String,
    pub metadata: Value,
    pub scope: Option<String>,
}

fn get_json(agent: &ureq::Agent, url: &str) -> Option<Value> {
    agent
        .get(url)
        .timeout(Duration::from_secs(20))
        .set("Accept", "application/json")
        .call()
        .ok()?
        .into_json()
        .ok()
}

/// Finds the authorization server for `server_url`. An MCP server that
/// answers without asking for authorization is an error: there is nothing
/// to sign in to.
pub fn discover(
    server_url: &str,
    headers: &std::collections::BTreeMap<String, String>,
    configured_scopes: Option<&str>,
) -> Result<Discovery> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .build();
    let probe = protocol::request(0, "server/discover", json!({}), &Era::Modern);
    let mut req = agent
        .post(server_url)
        .timeout(Duration::from_secs(30))
        .set("Content-Type", "application/json")
        .set("Accept", "application/json, text/event-stream")
        .set("MCP-Protocol-Version", protocol::MODERN)
        .set("Mcp-Method", "server/discover");
    for (k, v) in headers {
        req = req.set(k, v);
    }
    let challenge = match req.send_string(&probe.to_string()) {
        Err(ureq::Error::Status(401, r)) => {
            r.header("www-authenticate").unwrap_or_default().to_string()
        }
        Err(ureq::Error::Status(code, _)) if code != 401 => String::new(),
        Err(e) => bail!("could not reach {server_url}: {e}"),
        Ok(_) => bail!("{server_url} answered without asking for authorization; it needs no login"),
    };
    let pointed = challenge_param(&challenge, "resource_metadata");
    let mut tried = Vec::new();
    let candidates = match &pointed {
        Some(u) => vec![u.clone()],
        None => resource_metadata_urls(server_url)?,
    };
    let mut prm = None;
    for u in candidates {
        tried.push(u.clone());
        if let Some(v) = get_json(&agent, &u) {
            prm = Some(v);
            break;
        }
    }
    let prm = prm.ok_or_else(|| {
        anyhow!(
            "{server_url} does not say where to sign in (no protected resource metadata at {})",
            tried.join(", ")
        )
    })?;
    let resource = prm["resource"]
        .as_str()
        .ok_or_else(|| anyhow!("the protected resource metadata has no resource"))?
        .to_string();
    if !resource_matches(&resource, server_url) {
        bail!("the protected resource metadata is for {resource}, not {server_url}; not using it");
    }
    let issuer = prm["authorization_servers"][0]
        .as_str()
        .ok_or_else(|| anyhow!("the protected resource metadata names no authorization server"))?
        .to_string();
    let mut metadata = None;
    for u in issuer_metadata_urls(&issuer)? {
        if let Some(m) = get_json(&agent, &u) {
            metadata = Some(m);
            break;
        }
    }
    let metadata = metadata
        .ok_or_else(|| anyhow!("no metadata found for the authorization server {issuer}"))?;
    if metadata["issuer"].as_str() != Some(issuer.as_str()) {
        bail!(
            "the authorization server's metadata names issuer {}, not {issuer}; not using it",
            metadata["issuer"]
        );
    }
    let s256 = metadata["code_challenge_methods_supported"]
        .as_array()
        .is_some_and(|m| m.iter().any(|x| x == "S256"));
    if !s256 {
        bail!(
            "the authorization server {issuer} does not offer PKCE with S256, which MCP requires"
        );
    }
    Ok(Discovery {
        scope: scopes(
            configured_scopes,
            challenge_param(&challenge, "scope").as_deref(),
            &prm,
        ),
        resource,
        issuer,
        metadata,
    })
}

fn endpoint<'a>(m: &'a Value, key: &str) -> Result<&'a str> {
    m[key]
        .as_str()
        .ok_or_else(|| anyhow!("the authorization server has no {key}"))
}

pub(crate) fn token_request(
    agent: &ureq::Agent,
    url: &str,
    form: &[(&str, &str)],
) -> Result<Value> {
    match agent
        .post(url)
        .timeout(Duration::from_secs(30))
        .send_form(form)
    {
        Ok(r) => Ok(r.into_json()?),
        Err(ureq::Error::Status(code, r)) => {
            let body: Value = r.into_json().unwrap_or(Value::Null);
            bail!(
                "the token endpoint answered {code}: {} {}",
                body["error"].as_str().unwrap_or_default(),
                body["error_description"].as_str().unwrap_or_default()
            )
        }
        Err(e) => bail!("could not reach the token endpoint: {e}"),
    }
}

/// Applies a token response to what is stored.
fn absorb(s: &mut Stored, t: &Value, at: u64) -> Result<()> {
    s.access_token = t["access_token"]
        .as_str()
        .filter(|a| !a.is_empty())
        .ok_or_else(|| anyhow!("the token response has no access_token"))?
        .to_string();
    if let Some(r) = t["refresh_token"].as_str() {
        s.refresh_token = Some(r.to_string());
    }
    s.expires_at = t["expires_in"].as_u64().map(|e| at + e);
    if let Some(sc) = t["scope"].as_str() {
        s.scope = Some(sc.to_string());
    }
    Ok(())
}

/// Refreshes the stored token now. An error says to sign in again.
pub fn refresh(home: &Path, server: &str) -> Result<String> {
    let mut s =
        load(home, server)?.ok_or_else(|| anyhow!("not signed in: dizzi mcp login {server}"))?;
    let rt = s.refresh_token.clone().ok_or_else(|| {
        anyhow!("the token expired and cannot be refreshed: dizzi mcp login {server}")
    })?;
    let agent = ureq::agent();
    let mut form = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", rt.as_str()),
        ("client_id", s.client_id.as_str()),
        ("resource", s.resource.as_str()),
    ];
    let secret = s.client_secret.clone();
    if let Some(cs) = &secret {
        form.push(("client_secret", cs));
    }
    let t = token_request(&agent, &s.token_endpoint, &form).with_context(|| {
        format!("refreshing the token failed; sign in again: dizzi mcp login {server}")
    })?;
    absorb(&mut s, &t, now())?;
    save(home, server, &s)?;
    Ok(s.access_token)
}

/// The token to send to `server_url`, refreshed first if it is about to
/// expire. `None` if there is no login for this URL.
pub fn token(home: &Path, server: &str, server_url: &str) -> Result<Option<String>> {
    let Some(s) = load(home, server)? else {
        return Ok(None);
    };
    if s.server_url != server_url {
        return Ok(None);
    }
    match s.expires_at {
        Some(at) if at <= now() + EARLY_SECS => refresh(home, server).map(Some),
        _ => Ok(Some(s.access_token)),
    }
}

/// Waits for the browser to come back to `path`; returns its query.
pub(crate) fn wait_for_callback(
    listener: &TcpListener,
    path: &str,
) -> Result<Vec<(String, String)>> {
    listener.set_nonblocking(true)?;
    let started = Instant::now();
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                if let Some(q) = read_callback(stream, path)? {
                    return Ok(q);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if started.elapsed() > LOGIN_WAIT {
                    bail!("no sign-in came back within {}s", LOGIN_WAIT.as_secs());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

fn read_callback(mut stream: TcpStream, path: &str) -> Result<Option<Vec<(String, String)>>> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line)?;
    let target = line.split_whitespace().nth(1).unwrap_or_default();
    // The path exactly, then a query or nothing: `/callbackx` is not it.
    let query = match target.strip_prefix(path) {
        Some(q) if q.is_empty() || q.starts_with('?') => Some(q),
        _ => None,
    };
    let Some(query) = query else {
        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return Ok(None);
    };
    let q: Vec<(String, String)> =
        url::form_urlencoded::parse(query.trim_start_matches('?').as_bytes())
            .into_owned()
            .collect();
    let body = "<!doctype html><title>dizzi</title><p>dizzi: the sign-in came back. You can close this tab.</p>";
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    Ok(Some(q))
}

/// Opens `url` in the browser. The URL is always printed as well, so a
/// failure here only costs a copy and paste.
pub(crate) fn open_browser(url: &str) -> bool {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    std::process::Command::new(opener)
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Signs in to `server`'s authorization server through the browser and
/// stores the tokens. `browser` false only prints the URL.
pub fn login(
    home: &Path,
    server: &str,
    server_url: &str,
    headers: &std::collections::BTreeMap<String, String>,
    cfg: Option<&OAuth>,
    browser: bool,
    say: &mut dyn FnMut(&str),
) -> Result<()> {
    let d = discover(server_url, headers, cfg.and_then(|c| c.scopes.as_deref()))?;
    say(&format!("authorization server: {}", d.issuer));
    let port = cfg.and_then(|c| c.callback_port).unwrap_or(0);
    let listener = TcpListener::bind(("127.0.0.1", port))
        .with_context(|| format!("listen for the sign-in on 127.0.0.1:{port}"))?;
    let port = listener.local_addr()?.port();
    let redirect = format!("http://localhost:{port}/callback");
    let agent = ureq::agent();
    let (client_id, client_secret) = match cfg.and_then(|c| c.client_id.clone()) {
        Some(id) => (id, None),
        None => {
            let reg = endpoint(&d.metadata, "registration_endpoint").map_err(|_| {
                anyhow!("{} does not let clients register themselves; set oauth.client_id for {server} in mcp.toml", d.issuer)
            })?;
            let body = json!({
                "client_name": "dizzi",
                "redirect_uris": [redirect],
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
                "token_endpoint_auth_method": "none",
                "application_type": "native",
            });
            let r: Value = match agent
                .post(reg)
                .timeout(Duration::from_secs(30))
                .send_json(body)
            {
                Ok(r) => r.into_json()?,
                Err(ureq::Error::Status(code, r)) => bail!(
                    "registering with {} failed: HTTP {code} {}",
                    d.issuer,
                    r.into_string()
                        .unwrap_or_default()
                        .chars()
                        .take(300)
                        .collect::<String>()
                ),
                Err(e) => bail!("could not reach {reg}: {e}"),
            };
            (
                r["client_id"]
                    .as_str()
                    .ok_or_else(|| anyhow!("the registration answered without a client_id"))?
                    .to_string(),
                r["client_secret"].as_str().map(str::to_string),
            )
        }
    };
    let verifier = random()?;
    let state = random()?;
    let mut auth = url::Url::parse(endpoint(&d.metadata, "authorization_endpoint")?)?;
    {
        let mut q = auth.query_pairs_mut();
        q.append_pair("response_type", "code")
            .append_pair("client_id", &client_id)
            .append_pair("redirect_uri", &redirect)
            .append_pair("code_challenge", &pkce_challenge(&verifier))
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", &state)
            .append_pair("resource", &d.resource);
        if let Some(s) = &d.scope {
            q.append_pair("scope", s);
        }
    }
    say(&format!("sign in at:\n  {auth}"));
    if browser && !open_browser(auth.as_str()) {
        say("(could not open a browser; open the link above)");
    }
    let query = wait_for_callback(&listener, "/callback")?;
    let promised = d.metadata["authorization_response_iss_parameter_supported"] == true;
    let code = check_callback(&query, &state, &d.issuer, promised)?;
    let token_endpoint = endpoint(&d.metadata, "token_endpoint")?.to_string();
    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("redirect_uri", redirect.as_str()),
        ("client_id", client_id.as_str()),
        ("code_verifier", verifier.as_str()),
        ("resource", d.resource.as_str()),
    ];
    if let Some(cs) = &client_secret {
        form.push(("client_secret", cs));
    }
    let t = token_request(&agent, &token_endpoint, &form)?;
    let mut s = Stored {
        server_url: server_url.to_string(),
        resource: d.resource,
        issuer: d.issuer,
        token_endpoint,
        client_id,
        client_secret,
        access_token: String::new(),
        refresh_token: None,
        expires_at: None,
        scope: d.scope,
    };
    absorb(&mut s, &t, now())?;
    save(home, server, &s)?;
    say(&format!(
        "signed in; the token is in {}",
        key_path(home, server).display()
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenges_are_parsed_quoted_or_not() {
        let h = r#"Bearer resource_metadata="https://m.example/.well-known/oauth-protected-resource/mcp", scope="a b", error=invalid_token"#;
        assert_eq!(
            challenge_param(h, "resource_metadata").as_deref(),
            Some("https://m.example/.well-known/oauth-protected-resource/mcp")
        );
        assert_eq!(challenge_param(h, "scope").as_deref(), Some("a b"));
        assert_eq!(
            challenge_param(h, "error").as_deref(),
            Some("invalid_token")
        );
        assert_eq!(challenge_param("Bearer", "scope"), None);
    }

    #[test]
    fn well_known_urls_are_tried_in_the_specs_order() {
        assert_eq!(
            resource_metadata_urls("https://m.example/public/mcp").unwrap(),
            vec![
                "https://m.example/.well-known/oauth-protected-resource/public/mcp",
                "https://m.example/.well-known/oauth-protected-resource"
            ]
        );
        assert_eq!(
            resource_metadata_urls("https://m.example/").unwrap().len(),
            1
        );
        assert_eq!(
            issuer_metadata_urls("https://auth.example/tenant1").unwrap(),
            vec![
                "https://auth.example/.well-known/oauth-authorization-server/tenant1",
                "https://auth.example/.well-known/openid-configuration/tenant1",
                "https://auth.example/tenant1/.well-known/openid-configuration"
            ]
        );
        assert_eq!(
            issuer_metadata_urls("https://auth.example").unwrap()[1],
            "https://auth.example/.well-known/openid-configuration"
        );
    }

    #[test]
    fn metadata_for_another_resource_is_refused() {
        assert!(resource_matches(
            "https://m.example/mcp",
            "https://m.example/mcp"
        ));
        assert!(resource_matches(
            "https://m.example",
            "https://m.example/mcp"
        ));
        assert!(resource_matches(
            "https://M.example/mcp/",
            "https://m.example/mcp"
        ));
        assert!(!resource_matches(
            "https://evil.example/mcp",
            "https://m.example/mcp"
        ));
        assert!(!resource_matches(
            "https://m.example/other",
            "https://m.example/mcp"
        ));
        assert!(!resource_matches(
            "https://m.example/mc",
            "https://m.example/mcp"
        ));
    }

    #[test]
    fn pkce_matches_rfc_7636s_example() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let v = random().unwrap();
        assert_eq!(v.len(), 43);
        assert_ne!(v, random().unwrap());
    }

    #[test]
    fn the_callback_is_checked_before_its_code_is_used() {
        let q = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect()
        };
        let iss = "https://auth.example";
        assert_eq!(
            check_callback(&q(&[("code", "c"), ("state", "s")]), "s", iss, false).unwrap(),
            "c"
        );
        assert!(check_callback(&q(&[("code", "c"), ("state", "x")]), "s", iss, false).is_err());
        assert!(check_callback(&q(&[("code", "c"), ("state", "s")]), "s", iss, true).is_err());
        assert!(check_callback(
            &q(&[("code", "c"), ("state", "s"), ("iss", "https://evil")]),
            "s",
            iss,
            false
        )
        .is_err());
        assert!(check_callback(
            &q(&[("code", "c"), ("state", "s"), ("iss", iss)]),
            "s",
            iss,
            true
        )
        .is_ok());
        let e = check_callback(
            &q(&[("error", "access_denied"), ("state", "s")]),
            "s",
            iss,
            false,
        )
        .unwrap_err();
        assert!(e.to_string().contains("access_denied"));
    }

    #[test]
    fn scopes_prefer_configured_then_challenged_then_listed() {
        let prm = json!({"scopes_supported": ["r", "w"]});
        assert_eq!(scopes(Some("x"), Some("y"), &prm).as_deref(), Some("x"));
        assert_eq!(scopes(None, Some("y"), &prm).as_deref(), Some("y"));
        assert_eq!(scopes(None, None, &prm).as_deref(), Some("r w"));
        assert_eq!(scopes(None, None, &json!({})), None);
    }

    #[test]
    fn tokens_are_stored_privately_and_refresh_when_due() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(token(dir.path(), "s", "https://m/mcp").unwrap(), None);
        let access = format!("a-{}", std::process::id());
        let s = Stored {
            server_url: "https://m/mcp".into(),
            resource: "https://m/mcp".into(),
            issuer: "https://auth".into(),
            token_endpoint: "http://127.0.0.1:9/token".into(),
            client_id: "c".into(),
            client_secret: None,
            access_token: access.clone(),
            refresh_token: None,
            expires_at: Some(now() + 3600),
            scope: None,
        };
        save(dir.path(), "s", &s).unwrap();
        let mode = fs::metadata(key_path(dir.path(), "s"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(
            token(dir.path(), "s", "https://m/mcp").unwrap(),
            Some(access)
        );
        assert_eq!(token(dir.path(), "s", "https://other/mcp").unwrap(), None);
        save(
            dir.path(),
            "s",
            &Stored {
                expires_at: Some(now()),
                ..s
            },
        )
        .unwrap();
        let e = token(dir.path(), "s", "https://m/mcp")
            .unwrap_err()
            .to_string();
        assert!(e.contains("dizzi mcp login s"), "{e}");
        assert!(logout(dir.path(), "s").unwrap());
        assert!(!logout(dir.path(), "s").unwrap());
    }
}
