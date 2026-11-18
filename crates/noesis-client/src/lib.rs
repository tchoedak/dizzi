//! DaemonRpcClientAdapter: the sole client of the noesisd Unix socket.

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use noesis_contracts::rpc;
use serde::de::DeserializeOwned;
use serde::Serialize;

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("noesisd unreachable at {path}: {source}")]
    Unreachable { path: String, source: io::Error },
    #[error("noesisd error {code}: {message}")]
    Rpc { code: i64, message: String },
    #[error("protocol error talking to noesisd: {0}")]
    Protocol(String),
    #[error("io error talking to noesisd: {0}")]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone)]
pub struct DaemonClient {
    socket: PathBuf,
    timeout: Duration,
}

impl DaemonClient {
    pub fn new(socket: PathBuf) -> Self {
        Self {
            socket,
            timeout: Duration::from_secs(10),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn socket(&self) -> &PathBuf {
        &self.socket
    }

    /// One request, one response, one connection.
    pub fn call<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
    ) -> Result<R, ClientError> {
        let mut stream =
            UnixStream::connect(&self.socket).map_err(|source| ClientError::Unreachable {
                path: self.socket.display().to_string(),
                source,
            })?;
        stream.set_read_timeout(Some(self.timeout))?;
        stream.set_write_timeout(Some(self.timeout))?;

        let req = rpc::Request {
            jsonrpc: rpc::VERSION.to_string(),
            id: 1,
            method: method.to_string(),
            params: serde_json::to_value(params)
                .map_err(|e| ClientError::Protocol(format!("encode params: {e}")))?,
        };
        let mut line = serde_json::to_string(&req)
            .map_err(|e| ClientError::Protocol(format!("encode request: {e}")))?;
        line.push('\n');
        stream.write_all(line.as_bytes())?;

        let mut reader = BufReader::new(stream);
        let mut buf = String::new();
        if reader.read_line(&mut buf)? == 0 {
            return Err(ClientError::Protocol(
                "connection closed without a response".into(),
            ));
        }
        let resp: rpc::Response = serde_json::from_str(&buf)
            .map_err(|e| ClientError::Protocol(format!("decode response: {e}")))?;
        if let Some(err) = resp.error {
            return Err(ClientError::Rpc {
                code: err.code,
                message: err.message,
            });
        }
        let result = resp
            .result
            .ok_or_else(|| ClientError::Protocol("response has neither result nor error".into()))?;
        serde_json::from_value(result)
            .map_err(|e| ClientError::Protocol(format!("decode result: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_socket_is_unreachable_not_a_default() {
        let dir = tempfile::tempdir().unwrap();
        let c = DaemonClient::new(dir.path().join("nope.sock"));
        let err = c
            .call::<_, serde_json::Value>(rpc::PING, &serde_json::json!({}))
            .unwrap_err();
        assert!(matches!(err, ClientError::Unreachable { .. }), "{err}");
    }
}
