//! How JSON-RPC messages reach an MCP server: a child process over stdio
//! (one JSON message per line), or Streamable HTTP (one POST per message,
//! answered with JSON or a server-sent event stream). IO only; the
//! protocol's rules are in `protocol`.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio as Pipe};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::protocol::{self, Era};

/// Why a request got no result.
#[derive(Debug, Clone, PartialEq)]
pub enum Fail {
    /// The server answered with a JSON-RPC error.
    Rpc {
        code: i64,
        message: String,
    },
    /// An HTTP error status, with the JSON-RPC error code in its body if
    /// there was one.
    Http {
        status: u16,
        rpc_code: Option<i64>,
        body: String,
        www_authenticate: Option<String>,
    },
    Timeout(Duration),
    Interrupted,
    /// The server went away (the process exited, the stream ended).
    Closed(String),
    Io(String),
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fail::Rpc { code, message } => write!(f, "the server answered error {code}: {message}"),
            Fail::Http { status, body, .. } => {
                let body: String = body.chars().take(300).collect();
                write!(f, "HTTP {status}: {}", body.trim())
            }
            Fail::Timeout(d) => write!(f, "no answer within {}s", d.as_secs()),
            Fail::Interrupted => write!(f, "the human interrupted it"),
            Fail::Closed(why) => write!(f, "{why}"),
            Fail::Io(e) => write!(f, "{e}"),
        }
    }
}

/// A connection to one server.
pub trait Wire: Send {
    /// Sends `req` and waits for its result, until `timeout` or `stop()`.
    fn call(
        &mut self,
        req: &Value,
        timeout: Duration,
        stop: &dyn Fn() -> bool,
    ) -> Result<Value, Fail>;
    fn notify(&mut self, msg: &Value) -> Result<(), Fail>;
    /// The era later requests are sent in.
    fn set_era(&mut self, era: &Era);
    /// The OAuth access token sent from now on (HTTP only).
    fn set_token(&mut self, _token: Option<String>) {}
    /// Input schemas by tool name, for `x-mcp-header` (HTTP only).
    fn set_schemas(&mut self, _s: HashMap<String, Value>) {}
}

/// Response or error from a JSON-RPC response object.
fn answer(msg: &Value) -> Result<Value, Fail> {
    if let Some(e) = msg.get("error") {
        return Err(Fail::Rpc {
            code: e["code"].as_i64().unwrap_or(0),
            message: e["message"].as_str().unwrap_or_default().to_string(),
        });
    }
    Ok(msg.get("result").cloned().unwrap_or(Value::Null))
}

pub struct Stdio {
    child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
    rx: Receiver<Value>,
    log: PathBuf,
}

/// The tail of a server's log, for an error the human reads.
fn log_tail(log: &Path) -> String {
    let text = fs::read_to_string(log).unwrap_or_default();
    let lines: Vec<&str> = text.lines().rev().take(5).collect();
    if lines.is_empty() {
        String::new()
    } else {
        let last: Vec<&str> = lines.into_iter().rev().collect();
        format!("; its stderr ended:\n  {}", last.join("\n  "))
    }
}

fn write_line(stdin: &Mutex<ChildStdin>, msg: &Value) -> std::io::Result<()> {
    let mut line = serde_json::to_string(msg)?;
    line.push('\n');
    let mut s = stdin
        .lock()
        .map_err(|_| std::io::Error::other("stdin lock poisoned"))?;
    s.write_all(line.as_bytes())?;
    s.flush()
}

impl Stdio {
    /// Starts the server: dizzi's environment minus its API keys, plus
    /// `env`, in its own process group (the terminal's Ctrl-C reaches only
    /// dizzi), stderr appended to `log`.
    pub fn spawn(
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        cwd: Option<&Path>,
        log: &Path,
    ) -> Result<Stdio, Fail> {
        if let Some(d) = log.parent() {
            fs::create_dir_all(d).map_err(|e| Fail::Io(format!("create {}: {e}", d.display())))?;
        }
        let err = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .map_err(|e| Fail::Io(format!("open {}: {e}", log.display())))?;
        let mut cmd = Command::new(command);
        cmd.args(args)
            .envs(env)
            .stdin(Pipe::piped())
            .stdout(Pipe::piped())
            .stderr(err);
        for k in crate::tools::HIDDEN_ENV {
            cmd.env_remove(k);
        }
        if let Some(d) = cwd {
            cmd.current_dir(d);
        }
        cmd.process_group(0);
        let mut child = cmd
            .spawn()
            .map_err(|e| Fail::Io(format!("could not start {command}: {e}")))?;
        let stdin = Arc::new(Mutex::new(child.stdin.take().expect("piped stdin")));
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, rx) = mpsc::channel();
        let answer_to = stdin.clone();
        let mut noise: Option<File> = OpenOptions::new().append(true).open(log).ok();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if line.trim().is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                    if let Some(f) = &mut noise {
                        let _ = writeln!(f, "[dizzi: not JSON on stdout] {line}");
                    }
                    continue;
                };
                match (msg.get("method").and_then(Value::as_str), msg.get("id")) {
                    // The server asks something of dizzi: a ping is
                    // answered; dizzi offers nothing else.
                    (Some(method), Some(id)) => {
                        let reply = if method == "ping" {
                            json!({"jsonrpc": "2.0", "id": id, "result": {}})
                        } else {
                            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601,
                                "message": format!("dizzi does not support {method}")}})
                        };
                        let _ = write_line(&answer_to, &reply);
                    }
                    (Some(_), None) => {}
                    (None, Some(_)) => {
                        if tx.send(msg).is_err() {
                            break;
                        }
                    }
                    (None, None) => {}
                }
            }
        });
        Ok(Stdio {
            child,
            stdin,
            rx,
            log: log.to_path_buf(),
        })
    }

    fn closed(&mut self) -> Fail {
        // The reader saw end of file; give the process a moment to exit.
        let deadline = Instant::now() + Duration::from_millis(500);
        let status = loop {
            match self.child.try_wait() {
                Ok(Some(s)) => break Some(s),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                _ => break None,
            }
        };
        let how = status.map_or("closed its output".to_string(), |s| format!("exited ({s})"));
        Fail::Closed(format!("the server {how}{}", log_tail(&self.log)))
    }

    fn cancel(&self, id: &Value, why: &str) {
        let _ = write_line(
            &self.stdin,
            &protocol::notification(
                "notifications/cancelled",
                json!({"requestId": id, "reason": why}),
            ),
        );
    }
}

impl Wire for Stdio {
    fn call(
        &mut self,
        req: &Value,
        timeout: Duration,
        stop: &dyn Fn() -> bool,
    ) -> Result<Value, Fail> {
        let id = req["id"].clone();
        if write_line(&self.stdin, req).is_err() {
            return Err(self.closed());
        }
        let started = Instant::now();
        loop {
            match self.rx.recv_timeout(Duration::from_millis(50)) {
                Ok(msg) if msg["id"] == id => return answer(&msg),
                // An answer to a request given up on earlier.
                Ok(_) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(self.closed()),
                Err(RecvTimeoutError::Timeout) => {
                    if stop() {
                        self.cancel(&id, "the human interrupted the turn");
                        return Err(Fail::Interrupted);
                    }
                    if started.elapsed() >= timeout {
                        self.cancel(&id, "timed out");
                        return Err(Fail::Timeout(timeout));
                    }
                }
            }
        }
    }

    fn notify(&mut self, msg: &Value) -> Result<(), Fail> {
        write_line(&self.stdin, msg).map_err(|_| self.closed())
    }

    fn set_era(&mut self, _era: &Era) {}
}

impl Drop for Stdio {
    fn drop(&mut self) {
        crate::tools::kill_group(&mut self.child);
    }
}

pub struct Http {
    agent: ureq::Agent,
    url: String,
    headers: BTreeMap<String, String>,
    token: Option<String>,
    /// Handshake era only.
    session: Option<String>,
    /// `None` until the era is known; then sent as `MCP-Protocol-Version`.
    era: Option<Era>,
    schemas: HashMap<String, Value>,
}

/// What a POST came back with.
struct Reply {
    session: Option<String>,
    result: Result<Value, Fail>,
}

impl Http {
    pub fn new(url: &str, headers: BTreeMap<String, String>) -> Http {
        Http {
            agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(15))
                .build(),
            url: url.to_string(),
            headers,
            token: None,
            session: None,
            era: None,
            schemas: HashMap::new(),
        }
    }

    /// The request a message goes out as, with every header the era needs.
    fn post(&self, msg: &Value, era: Option<&Era>, timeout: Duration) -> ureq::Request {
        let mut r = self
            .agent
            .post(&self.url)
            .timeout(timeout)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json, text/event-stream");
        for (k, v) in &self.headers {
            r = r.set(k, v);
        }
        if let Some(t) = &self.token {
            r = r.set("Authorization", &format!("Bearer {t}"));
        }
        let method = msg["method"].as_str().unwrap_or_default();
        match era {
            Some(Era::Modern) => {
                r = r
                    .set("MCP-Protocol-Version", protocol::MODERN)
                    .set("Mcp-Method", method);
                if let Some(n) = msg["params"]["name"]
                    .as_str()
                    .or(msg["params"]["uri"].as_str())
                {
                    r = r.set("Mcp-Name", &protocol::header_value(n));
                }
                if method == "tools/call" {
                    let tool = msg["params"]["name"].as_str().unwrap_or_default();
                    if let Some(s) = self.schemas.get(tool) {
                        for (k, v) in protocol::param_headers(s, &msg["params"]["arguments"]) {
                            r = r.set(&k, &v);
                        }
                    }
                }
            }
            Some(Era::Legacy(v)) if !v.is_empty() => {
                r = r.set("MCP-Protocol-Version", v);
            }
            _ => {}
        }
        if let Some(s) = &self.session {
            r = r.set("Mcp-Session-Id", s);
        }
        r
    }
}

/// Reads one response: JSON, or an event stream up to the message that
/// answers `id`.
fn read_reply(resp: ureq::Response, id: &Value) -> Reply {
    let session = resp.header("mcp-session-id").map(str::to_string);
    let status = resp.status();
    let kind = resp.content_type().to_string();
    let result = if status == 202 {
        Ok(Value::Null)
    } else if kind == "text/event-stream" {
        let mut data = String::new();
        let mut found = None;
        for line in BufReader::new(resp.into_reader()).lines() {
            let Ok(line) = line else { break };
            if let Some(d) = line.strip_prefix("data:") {
                data.push_str(d.strip_prefix(' ').unwrap_or(d));
                data.push('\n');
            } else if line.is_empty() && !data.is_empty() {
                if let Ok(msg) = serde_json::from_str::<Value>(&data) {
                    if &msg["id"] == id && msg.get("method").is_none() {
                        found = Some(answer(&msg));
                        break;
                    }
                }
                data.clear();
            }
        }
        found.unwrap_or_else(|| {
            Err(Fail::Closed(
                "the response stream ended without an answer".into(),
            ))
        })
    } else {
        let mut body = String::new();
        match resp.into_reader().take(64 << 20).read_to_string(&mut body) {
            Err(e) => Err(Fail::Io(format!("reading the response: {e}"))),
            Ok(_) => match serde_json::from_str::<Value>(&body) {
                Ok(msg) => answer(&msg),
                Err(_) => Err(Fail::Io(format!(
                    "the response is not JSON ({kind}): {}",
                    body.chars().take(200).collect::<String>()
                ))),
            },
        }
    };
    Reply { session, result }
}

fn status_fail(code: u16, resp: ureq::Response) -> Fail {
    let www_authenticate = resp.header("www-authenticate").map(str::to_string);
    let mut body = String::new();
    let _ = resp.into_reader().take(16 << 10).read_to_string(&mut body);
    let rpc_code = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|v| v["error"]["code"].as_i64());
    Fail::Http {
        status: code,
        rpc_code,
        body,
        www_authenticate,
    }
}

impl Wire for Http {
    fn call(
        &mut self,
        req: &Value,
        timeout: Duration,
        stop: &dyn Fn() -> bool,
    ) -> Result<Value, Fail> {
        // On its own thread, so an interrupt returns at once; the request
        // ends at its own timeout.
        let r = self.post(req, self.era.as_ref(), timeout);
        let body = req.to_string();
        let id = req["id"].clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let reply = match r.send_string(&body) {
                Ok(resp) => read_reply(resp, &id),
                Err(ureq::Error::Status(code, resp)) => Reply {
                    session: None,
                    result: Err(status_fail(code, resp)),
                },
                Err(e) => Reply {
                    session: None,
                    result: Err(Fail::Io(e.to_string())),
                },
            };
            let _ = tx.send(reply);
        });
        let started = Instant::now();
        loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(reply) => {
                    if reply.session.is_some() && !matches!(self.era, Some(Era::Modern)) {
                        self.session = reply.session;
                    }
                    return reply.result;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(Fail::Closed("the request ended without an answer".into()))
                }
                Err(RecvTimeoutError::Timeout) => {
                    if stop() {
                        return Err(Fail::Interrupted);
                    }
                    // ureq's own timeout ends it; this is a backstop.
                    if started.elapsed() >= timeout + Duration::from_secs(5) {
                        return Err(Fail::Timeout(timeout));
                    }
                }
            }
        }
    }

    fn notify(&mut self, msg: &Value) -> Result<(), Fail> {
        match self
            .post(msg, self.era.as_ref(), Duration::from_secs(30))
            .send_string(&msg.to_string())
        {
            Ok(_) => Ok(()),
            Err(ureq::Error::Status(code, resp)) => Err(status_fail(code, resp)),
            Err(e) => Err(Fail::Io(e.to_string())),
        }
    }

    fn set_era(&mut self, era: &Era) {
        self.era = Some(era.clone());
    }

    fn set_token(&mut self, token: Option<String>) {
        self.token = token;
    }

    fn set_schemas(&mut self, s: HashMap<String, Value>) {
        self.schemas = s;
    }
}
