//! End-to-end checks of the MCP client against fake servers: real child
//! processes over stdio, and a real HTTP server (with an authorization
//! server) on a local socket.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::config::{self, Config, Server};
use super::*;

const FAKE: &str = r#"#!/bin/sh
mode="$MODE"
if [ "$mode" = exit-first ]; then
  if [ -e "$MARK" ]; then mode=legacy; else : > "$MARK"; fi
fi
echo "fake server starting in $mode" >&2
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$SEEN"
  id=$(printf '%s' "$line" | sed -n 's/^{"id":\([0-9][0-9]*\),.*/\1/p')
  method=$(printf '%s' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
  case "$method" in
    server/discover)
      case "$mode" in
        modern) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"supportedVersions\":[\"2026-07-28\",\"2025-11-25\"]}}";;
        exit-first) exit 0;;
        *) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"error\":{\"code\":-32601,\"message\":\"Method not found\"}}";;
      esac;;
    initialize) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"serverInfo\":{\"name\":\"fake\",\"version\":\"1\"}}}";;
    tools/list)
      echo "this line is not JSON"
      echo '{"jsonrpc":"2.0","id":"p1","method":"ping"}'
      echo '{"jsonrpc":"2.0","method":"notifications/message","params":{}}'
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"tools\":[{\"name\":\"echo\",\"description\":\"Echoes\",\"inputSchema\":{\"type\":\"object\",\"properties\":{\"text\":{\"type\":\"string\"}}}},{\"name\":\"slow\",\"inputSchema\":{\"type\":\"object\"}},{\"name\":\"hidden\"}]}}";;
    tools/call)
      case "$line" in
        *'"name":"slow"'*) sleep 30;;
        *) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"echo from $mode\"}]}}";;
      esac;;
  esac
done
"#;

struct Fake {
    dir: tempfile::TempDir,
}

impl Fake {
    fn new() -> Fake {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("fake.sh");
        std::fs::write(&p, FAKE).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        Fake { dir }
    }

    fn server(&self, mode: &str) -> Server {
        let d = self.dir.path();
        Server {
            command: Some(d.join("fake.sh").display().to_string()),
            env: BTreeMap::from([
                ("MODE".into(), mode.into()),
                (
                    "MARK".into(),
                    d.join(format!("{mode}.mark")).display().to_string(),
                ),
                (
                    "SEEN".into(),
                    d.join(format!("{mode}.seen")).display().to_string(),
                ),
            ]),
            disabled_tools: vec!["hidden".into()],
            startup_timeout_secs: Some(10),
            enabled: true,
            ..Server::default()
        }
    }

    fn seen(&self, mode: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(format!("{mode}.seen"))).unwrap_or_default()
    }
}

fn no_env(_: &str) -> Option<String> {
    None
}

#[test]
fn stdio_servers_of_both_eras_connect_list_and_call() {
    let f = Fake::new();
    let home = f.dir.path().join("home");
    let cfg = Config {
        servers: BTreeMap::from([
            ("new".to_string(), f.server("modern")),
            ("old".to_string(), f.server("legacy")),
            ("flaky".to_string(), f.server("exit-first")),
            (
                "broken".to_string(),
                Server {
                    command: Some("/nonexistent/mcp-server".into()),
                    enabled: true,
                    ..Server::default()
                },
            ),
        ]),
    };
    let (mcp, started) = Mcp::start(&cfg, &home, Path::new("/any"), &no_env);
    let by = |n: &str| {
        started
            .iter()
            .find(|s| s.server == n)
            .unwrap()
            .result
            .clone()
    };
    assert_eq!(by("new").unwrap(), ("2026-07-28".to_string(), 2, 1));
    assert_eq!(by("old").unwrap(), ("2025-06-18".to_string(), 2, 1));
    assert_eq!(
        by("flaky").unwrap().0,
        "2025-06-18",
        "started again for the handshake"
    );
    assert!(by("broken").unwrap_err().contains("could not start"));

    let names: Vec<&str> = mcp.tools.iter().map(|t| t.name.as_str()).collect();
    assert!(names.contains(&"mcp__new__echo") && !names.iter().any(|n| n.ends_with("hidden")));
    let o = mcp.call("mcp__new__echo", &json!({"text": "hi"}), &|| false);
    assert_eq!(
        (o.content.as_str(), o.is_error),
        ("echo from modern", false)
    );
    assert_eq!(o.host_tool, "mcp__new__echo");
    assert_eq!(
        mcp.call("mcp__old__echo", &json!({}), &|| false).content,
        "echo from legacy"
    );
    assert!(mcp
        .call("mcp__old__echo", &json!("[1]"), &|| false)
        .content
        .starts_with("not run"));

    // What each server was sent: the current era's _meta, the older
    // era's handshake, and the answer to the server's ping.
    let new = f.seen("modern");
    assert!(new.contains("io.modelcontextprotocol/protocolVersion") && !new.contains("initialize"));
    let old = f.seen("legacy");
    assert!(old.contains(r#""method":"initialize""#) && old.contains("notifications/initialized"));
    assert!(
        old.contains(r#"{"id":"p1","jsonrpc":"2.0","result":{}}"#),
        "{old}"
    );
    let note = mcp.prompt_note().unwrap();
    assert!(
        note.contains("new (2)") && note.contains("old (2)"),
        "{note}"
    );
    assert!(home.join("mcp-logs/new.log").exists());
}

#[test]
fn an_interrupt_ends_a_running_call_at_once_and_a_resume_keeps_the_tool_list() {
    let f = Fake::new();
    let home = f.dir.path().join("home");
    let cfg = Config {
        servers: BTreeMap::from([("s".to_string(), f.server("modern"))]),
    };
    let (mcp, _) = Mcp::start(&cfg, &home, Path::new("/any"), &no_env);
    let started = Instant::now();
    let o = mcp.call("mcp__s__slow", &json!({}), &|| {
        started.elapsed() > Duration::from_millis(300)
    });
    assert!(o.is_error && o.content.contains("interrupted"), "{o:?}");
    assert!(started.elapsed() < Duration::from_secs(3));
    let recorded = mcp.tools.clone();
    drop(mcp);

    // The server gained a tool since: the resumed session still offers
    // only what it recorded. A server gone from the config fails its calls.
    let mut fewer = recorded.clone();
    fewer.retain(|t| t.tool == "echo");
    let (r, s) = Mcp::resume(fewer.clone(), &cfg, &home, &no_env);
    assert_eq!(r.tools, fewer);
    assert!(s[0].result.is_ok());
    assert_eq!(
        r.call("mcp__s__echo", &json!({}), &|| false).content,
        "echo from modern"
    );
    let (gone, s) = Mcp::resume(fewer, &Config::default(), &home, &no_env);
    assert!(s[0]
        .result
        .as_ref()
        .unwrap_err()
        .contains("no longer in mcp.toml"));
    let o = gone.call("mcp__s__echo", &json!({}), &|| false);
    assert!(o.is_error && o.content.contains("not connected"), "{o:?}");
}

/// A request as the fake HTTP server saw it.
#[derive(Debug, Clone)]
struct Seen {
    method: String,
    target: String,
    headers: BTreeMap<String, String>,
    body: String,
}

type Handler = dyn Fn(&Seen, u16) -> (u16, Vec<(String, String)>, String) + Send + Sync;

/// A one-thread HTTP/1.1 server on 127.0.0.1; returns its port and what it
/// saw.
fn serve(handler: Arc<Handler>) -> (u16, Arc<Mutex<Vec<Seen>>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut line = String::new();
            if r.read_line(&mut line).is_err() {
                continue;
            }
            let mut parts = line.split_whitespace();
            let (method, target) = (
                parts.next().unwrap_or("").to_string(),
                parts.next().unwrap_or("").to_string(),
            );
            let mut headers = BTreeMap::new();
            loop {
                let mut h = String::new();
                r.read_line(&mut h).unwrap();
                if h.trim().is_empty() {
                    break;
                }
                if let Some((k, v)) = h.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }
            let n: usize = headers
                .get("content-length")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let mut body = vec![0; n];
            r.read_exact(&mut body).unwrap();
            let req = Seen {
                method,
                target,
                headers,
                body: String::from_utf8_lossy(&body).into(),
            };
            log.lock().unwrap().push(req.clone());
            let (status, hs, body) = handler(&req, port);
            let mut out = format!(
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                body.len()
            );
            for (k, v) in hs {
                out.push_str(&format!("{k}: {v}\r\n"));
            }
            out.push_str("\r\n");
            out.push_str(&body);
            let _ = s.write_all(out.as_bytes());
        }
    });
    (port, seen)
}

fn rpc(req: &Seen) -> (Value, String) {
    let v: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
    let m = v["method"].as_str().unwrap_or_default().to_string();
    (v, m)
}

fn json_reply(v: Value) -> (u16, Vec<(String, String)>, String) {
    (
        200,
        vec![("Content-Type".into(), "application/json".into())],
        v.to_string(),
    )
}

#[test]
fn a_handshake_era_http_server_gets_its_session_and_version_headers() {
    let (port, seen) = serve(Arc::new(|req: &Seen, _| {
        let (v, m) = rpc(req);
        let id = v["id"].clone();
        match m.as_str() {
            // An older server: no such method without a session.
            "server/discover" => (
                400,
                vec![],
                "Bad Request: No valid session ID provided".into(),
            ),
            "initialize" => (
                200,
                vec![
                    ("Content-Type".into(), "text/event-stream".into()),
                    ("Mcp-Session-Id".into(), "sess-1".into()),
                ],
                format!(
                    "event: message\ndata: {}\n\n",
                    json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": "2025-11-25", "capabilities": {}}})
                ),
            ),
            "notifications/initialized" => (202, vec![], String::new()),
            "tools/list" => json_reply(
                json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [{"name": "t", "inputSchema": {"type": "object"}}]}}),
            ),
            _ => json_reply(
                json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": "ok"}]}}),
            ),
        }
    }));
    let s = Server {
        url: Some(format!("http://127.0.0.1:{port}/mcp")),
        headers: BTreeMap::from([("X-Team".into(), "core".into())]),
        enabled: true,
        ..Server::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let mut c = client::Client::connect("h", &s, dir.path(), &no_env).unwrap();
    assert_eq!(c.era, protocol::Era::Legacy("2025-11-25".into()));
    assert_eq!(
        c.call("t", &json!({}), &|| false).unwrap()["content"][0]["text"],
        "ok"
    );
    let seen = seen.lock().unwrap();
    let call = seen.last().unwrap();
    assert_eq!(call.headers["mcp-session-id"], "sess-1");
    assert_eq!(call.headers["mcp-protocol-version"], "2025-11-25");
    assert_eq!(call.headers["x-team"], "core");
    assert!(
        !seen[1].headers.contains_key("mcp-protocol-version"),
        "initialize goes without one"
    );
}

#[test]
fn a_key_saved_by_mcp_is_sent_and_a_refused_one_says_to_set_it_again() {
    let want = format!("k{}", std::process::id());
    let expected = want.clone();
    let (port, seen) = serve(Arc::new(move |req: &Seen, _| {
        let (v, m) = rpc(req);
        let id = v["id"].clone();
        if req.headers.get("x-api-key") != Some(&expected) {
            return (401, vec![], String::new());
        }
        match m.as_str() {
            "server/discover" => json_reply(
                json!({"jsonrpc": "2.0", "id": id, "result": {"supportedVersions": ["2026-07-28"]}}),
            ),
            _ => json_reply(
                json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [{"name": "t", "inputSchema": {"type": "object"}}]}}),
            ),
        }
    }));
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let s = Server {
        url: Some(format!("http://127.0.0.1:{port}/mcp")),
        secret_header: Some("X-API-Key".into()),
        enabled: true,
        ..Server::default()
    };
    let missing = client::Client::connect("k", &s, home, &no_env)
        .err()
        .unwrap();
    assert!(missing.contains("saved key is missing"), "{missing}");
    assert!(
        seen.lock().unwrap().is_empty(),
        "nothing is sent without the key"
    );

    config::save_secret(home, "k", "wrong").unwrap();
    let refused = client::Client::connect("k", &s, home, &no_env)
        .err()
        .unwrap();
    assert!(
        refused.contains("refused the saved key") && refused.contains("/mcp"),
        "{refused}"
    );

    config::save_secret(home, "k", &want).unwrap();
    let c = client::Client::connect("k", &s, home, &no_env).unwrap();
    assert_eq!(c.tools.len(), 1);
    assert!(!seen
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.headers.contains_key("authorization")));
}

#[test]
fn an_oauth_server_needs_a_login_then_signs_in_with_pkce_and_the_resource() {
    let codes: Arc<Mutex<BTreeMap<String, String>>> = Arc::default();
    let token = format!("tok-{}", std::process::id());
    let (t2, c2) = (token.clone(), codes.clone());
    let (port, seen) = serve(Arc::new(move |req: &Seen, port| {
        let base = format!("http://127.0.0.1:{port}");
        let path = req.target.split('?').next().unwrap_or_default();
        let q: BTreeMap<String, String> =
            url::form_urlencoded::parse(req.target.split_once('?').map_or("", |x| x.1).as_bytes())
                .into_owned()
                .collect();
        let form: BTreeMap<String, String> = url::form_urlencoded::parse(req.body.as_bytes())
            .into_owned()
            .collect();
        match (req.method.as_str(), path) {
            ("POST", "/mcp") => {
                if req.headers.get("authorization") != Some(&format!("Bearer {t2}")) {
                    return (
                        401,
                        vec![(
                            "WWW-Authenticate".into(),
                            format!(
                                r#"Bearer resource_metadata="{base}/.well-known/oauth-protected-resource/mcp", scope="tools""#
                            ),
                        )],
                        String::new(),
                    );
                }
                let (v, m) = rpc(req);
                let id = v["id"].clone();
                match m.as_str() {
                    "server/discover" => json_reply(
                        json!({"jsonrpc": "2.0", "id": id, "result": {"supportedVersions": ["2026-07-28"]}}),
                    ),
                    "tools/list" => json_reply(
                        json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [{"name": "who", "inputSchema": {"type": "object"}}]}}),
                    ),
                    _ => json_reply(
                        json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": "you"}]}}),
                    ),
                }
            }
            ("GET", "/.well-known/oauth-protected-resource/mcp") => json_reply(
                json!({"resource": format!("{base}/mcp"), "authorization_servers": [base]}),
            ),
            ("GET", "/.well-known/oauth-authorization-server") => json_reply(json!({
                "issuer": base, "authorization_endpoint": format!("{base}/authorize"),
                "token_endpoint": format!("{base}/token"), "registration_endpoint": format!("{base}/register"),
                "code_challenge_methods_supported": ["S256"], "authorization_response_iss_parameter_supported": true})),
            ("POST", "/register") => json_reply(json!({"client_id": "client-1"})),
            ("GET", "/authorize") => {
                c2.lock()
                    .unwrap()
                    .insert("challenge".into(), q["code_challenge"].clone());
                let to = format!(
                    "{}?code=code-1&state={}&iss={}",
                    q["redirect_uri"],
                    q["state"],
                    url::form_urlencoded::byte_serialize(base.as_bytes()).collect::<String>()
                );
                (302, vec![("Location".into(), to)], String::new())
            }
            ("POST", "/token") => {
                let ok = form["code"] == "code-1"
                    && form["client_id"] == "client-1"
                    && form["resource"] == format!("{base}/mcp")
                    && oauth::pkce_challenge(&form["code_verifier"])
                        == c2.lock().unwrap()["challenge"];
                if ok {
                    json_reply(
                        json!({"access_token": t2, "token_type": "Bearer", "expires_in": 3600, "refresh_token": "r"}),
                    )
                } else {
                    (400, vec![], r#"{"error":"invalid_grant"}"#.into())
                }
            }
            _ => (404, vec![], String::new()),
        }
    }));
    let url = format!("http://127.0.0.1:{port}/mcp");
    let s = Server {
        url: Some(url.clone()),
        enabled: true,
        ..Server::default()
    };
    let home = tempfile::tempdir().unwrap();
    let e = client::Client::connect("acct", &s, home.path(), &no_env)
        .err()
        .unwrap();
    assert_eq!(e, "needs a login: dizzi mcp login acct");

    // The "browser": follows the sign-in link, which redirects to the
    // loopback callback.
    let mut said = Vec::new();
    oauth::login(
        home.path(),
        "acct",
        &url,
        &BTreeMap::new(),
        None,
        false,
        &mut |l: &str| {
            said.push(l.to_string());
            if let Some(link) = l.strip_prefix("sign in at:\n  ") {
                let link = link.to_string();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(100));
                    let _ = ureq::get(&link).call();
                });
            }
        },
    )
    .unwrap();
    let authorize = seen
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.target.starts_with("/authorize"))
        .unwrap()
        .target
        .clone();
    assert!(
        authorize.contains("code_challenge_method=S256") && authorize.contains("scope=tools"),
        "{authorize}"
    );
    assert!(authorize.contains(&format!(
        "resource={}",
        url::form_urlencoded::byte_serialize(url.as_bytes()).collect::<String>()
    )));

    let mut c = client::Client::connect("acct", &s, home.path(), &no_env).unwrap();
    assert_eq!(c.era, protocol::Era::Modern);
    assert_eq!(
        c.call("who", &json!({}), &|| false).unwrap()["content"][0]["text"],
        "you"
    );
    let last = seen.lock().unwrap().last().unwrap().clone();
    assert_eq!(
        (
            last.headers["mcp-method"].as_str(),
            last.headers["mcp-name"].as_str()
        ),
        ("tools/call", "who")
    );
}
