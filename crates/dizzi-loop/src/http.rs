//! A streaming POST to a model API, shared by the providers: retries what
//! is retryable (408, 409, 429, 5xx, a dropped connection, a stream that
//! broke off), honors `retry-after`, and gives up at once on an interrupt.
//! Spent usage (`failover::exhausted`) is never retried: it is an
//! `Exhausted` error, which the agent fails over on.
//! What the stream's events mean is the provider's `Assembler`.

use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use serde_json::Value;

use crate::interrupt::Interrupted;
use crate::sse::{Shown, StreamError};

/// The APIs send something at least this often while a response streams
/// (Anthropic pings; others send tokens), so a longer silence means the
/// connection is gone. A local model loading from disk can be slow to
/// start, which this also covers.
const READ_TIMEOUT: Duration = Duration::from_secs(300);
const RETRIES: u32 = 3;

/// Builds one response from a stream's `data:` payloads.
pub trait Assembler {
    /// One event's data. Returns what to show for it, if anything.
    fn feed(&mut self, data: &str) -> Result<Option<Shown>>;
    /// The whole message, in the Messages API's shape. A stream that ended
    /// early is a retryable `StreamError`.
    fn finish(self: Box<Self>) -> Result<Value>;
}

/// No overall timeout: a long response streams for as long as it takes. A
/// silent connection is caught by the read timeout.
pub fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(30))
        .timeout_read(READ_TIMEOUT)
        .build()
}

/// The statuses a request is sent again on: timeouts, conflicts, rate
/// limits and server errors. Refusals that explain a status (`Refusal`)
/// use it too unless they know better.
pub fn retryable_status(code: u16) -> bool {
    code == 429 || code == 408 || code == 409 || code >= 500
}

pub struct Post<'a> {
    pub agent: &'a ureq::Agent,
    pub url: &'a str,
    pub headers: &'a [(&'a str, String)],
    pub body: &'a Value,
    /// For errors: "the Messages API", "ollama".
    pub what: &'a str,
    /// The provider's reading of an HTTP error (its status and body),
    /// where it knows better than the status alone; `None` for the rule
    /// above.
    pub explain: Option<fn(u16, &str) -> Option<Refusal>>,
}

/// What a provider makes of an HTTP error: the sentence to show, and
/// whether sending again could help.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub message: String,
    pub retry: bool,
}

pub fn stream(
    p: &Post,
    stop: &AtomicBool,
    on: &mut dyn FnMut(Shown),
    new: &dyn Fn() -> Box<dyn Assembler>,
) -> Result<Value> {
    let mut attempt = 0;
    loop {
        if stop.load(Ordering::SeqCst) {
            return Err(Interrupted.into());
        }
        let mut req = p.agent.post(p.url).set("content-type", "application/json");
        for (k, v) in p.headers {
            req = req.set(k, v);
        }
        let wait = match req.send_json(p.body.clone()) {
            Ok(r) => match read(r, stop, on, new()) {
                Ok(m) => return Ok(m),
                Err(e) => {
                    if e.is::<Interrupted>() {
                        return Err(e);
                    }
                    let retryable = e.downcast_ref::<StreamError>().is_some_and(|s| s.retryable);
                    if !retryable || attempt >= RETRIES {
                        return Err(e.context(format!("read {}'s response stream", p.what)));
                    }
                    on(Shown::Retry(format!("{e:#}")));
                    Duration::from_secs(1 << attempt)
                }
            },
            Err(ureq::Error::Status(code, r)) => {
                let retry_after = r
                    .header("retry-after")
                    .and_then(|v| v.trim().parse::<u64>().ok());
                let should_retry = r.header("x-should-retry") != Some("false");
                let text = r.into_string().unwrap_or_default();
                let explained = p.explain.and_then(|f| f(code, &text));
                if let Some(why) = crate::failover::exhausted(code, &text, retry_after) {
                    return Err(crate::failover::Exhausted {
                        what: p.what.to_string(),
                        why: explained.map_or(why, |e| e.message),
                    }
                    .into());
                }
                let retryable = match &explained {
                    Some(e) => e.retry,
                    None => retryable_status(code) && should_retry,
                };
                if !retryable || attempt >= RETRIES {
                    match explained {
                        Some(e) => bail!("{} returned {code}: {}", p.what, e.message),
                        None => bail!("{} returned {code}: {}", p.what, error_message(&text)),
                    }
                }
                Duration::from_secs(
                    retry_after
                        .unwrap_or(1 << attempt)
                        .min(crate::failover::MAX_WAIT_SECS),
                )
            }
            Err(e) => {
                if attempt >= RETRIES {
                    return Err(anyhow!(e).context(format!("call {} at {}", p.what, p.url)));
                }
                Duration::from_secs(1 << attempt)
            }
        };
        attempt += 1;
        // The backoff ends early on an interrupt.
        let until = std::time::Instant::now() + wait;
        while std::time::Instant::now() < until && !stop.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Reads a response's events as they arrive. A connection that drops
/// mid-stream is a retryable `StreamError`.
fn read(
    r: ureq::Response,
    stop: &AtomicBool,
    on: &mut dyn FnMut(Shown),
    mut acc: Box<dyn Assembler>,
) -> Result<Value> {
    for line in BufReader::new(r.into_reader()).lines() {
        if stop.load(Ordering::SeqCst) {
            return Err(Interrupted.into());
        }
        let line = line.map_err(|e| StreamError {
            message: format!("the connection broke mid-stream: {e}"),
            retryable: true,
        })?;
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        if let Some(s) = acc.feed(data.trim())? {
            on(s);
        }
    }
    acc.finish()
}

/// The API's error message (`{"error": {"message": ...}}`, which Anthropic,
/// OpenAI and Ollama all send), or the raw body.
pub fn error_message(body: &str) -> String {
    let v = serde_json::from_str::<Value>(body).ok();
    v.as_ref()
        .and_then(|v| {
            v["error"]["message"]
                .as_str()
                .or_else(|| v["error"].as_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| body.chars().take(500).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A server that answers every request with `status`, `headers` and
    /// `body`; the receiver gets one message per request.
    fn serve(
        status: u16,
        headers: &'static str,
        body: &'static str,
    ) -> (String, std::sync::mpsc::Receiver<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap();
                    }
                    if line.trim().is_empty() {
                        break;
                    }
                }
                let mut sent = vec![0; length];
                std::io::Read::read_exact(&mut reader, &mut sent).unwrap();
                let _ = tx.send(());
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        (url, rx)
    }

    struct Never;
    impl Assembler for Never {
        fn feed(&mut self, _: &str) -> Result<Option<Shown>> {
            Ok(None)
        }
        fn finish(self: Box<Self>) -> Result<Value> {
            unreachable!("no response in these tests streams")
        }
    }

    fn post(url: &str) -> Result<Value> {
        let agent = agent();
        let body = serde_json::json!({});
        let p = Post {
            agent: &agent,
            url,
            headers: &[],
            body: &body,
            what: "the test API",
            explain: None,
        };
        stream(&p, &AtomicBool::new(false), &mut |_| {}, &|| {
            Box::new(Never)
        })
    }

    #[test]
    fn spent_usage_is_sent_once_and_is_an_exhausted_error() {
        let (url, seen) = serve(
            429,
            "",
            r#"{"error": {"code": "insufficient_quota", "message": "You exceeded your current quota"}}"#,
        );
        let e = post(&url).unwrap_err();
        let x = e
            .downcast_ref::<crate::failover::Exhausted>()
            .unwrap_or_else(|| panic!("not exhausted: {e:#}"));
        assert_eq!(x.why, "You exceeded your current quota");
        assert_eq!(seen.try_iter().count(), 1, "spent usage is never retried");
    }

    #[test]
    fn a_wait_longer_than_a_minute_is_spent_usage_not_a_retry() {
        let (url, seen) = serve(
            429,
            "retry-after: 3600\r\n",
            r#"{"error": {"message": "slow down"}}"#,
        );
        let e = post(&url).unwrap_err();
        assert!(e.is::<crate::failover::Exhausted>(), "{e:#}");
        assert!(format!("{e}").contains("rate limited for 3600s"), "{e}");
        assert_eq!(seen.try_iter().count(), 1);
    }

    #[test]
    fn error_bodies_give_their_message() {
        assert_eq!(
            error_message(r#"{"error": {"message": "bad key"}}"#),
            "bad key"
        );
        assert_eq!(
            error_message(r#"{"error": "model not found"}"#),
            "model not found"
        );
        assert_eq!(error_message("plain"), "plain");
    }
}
