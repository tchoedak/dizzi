//! Shared types that cross Noesis process boundaries. Data only, no behavior
//! beyond trivial conversions. Changes here are protocol changes.

use serde::{Deserialize, Serialize};

/// Lifecycle of a feedback note (inspiration 18.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FeedbackStatus {
    New,
    Working,
    Resolved,
    Wontfix,
    NeedsHuman,
}

impl FeedbackStatus {
    pub const ALL: [FeedbackStatus; 5] = [
        FeedbackStatus::New,
        FeedbackStatus::Working,
        FeedbackStatus::Resolved,
        FeedbackStatus::Wontfix,
        FeedbackStatus::NeedsHuman,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            FeedbackStatus::New => "new",
            FeedbackStatus::Working => "working",
            FeedbackStatus::Resolved => "resolved",
            FeedbackStatus::Wontfix => "wontfix",
            FeedbackStatus::NeedsHuman => "needs-human",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.as_str() == s)
    }

    /// Terminal states are never picked up by the dispatcher again.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            FeedbackStatus::Resolved | FeedbackStatus::Wontfix | FeedbackStatus::NeedsHuman
        )
    }
}

/// Where a note was left from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FeedbackSource {
    Hook,
    Cli,
}

impl FeedbackSource {
    pub fn as_str(self) -> &'static str {
        match self {
            FeedbackSource::Hook => "hook",
            FeedbackSource::Cli => "cli",
        }
    }
}

/// What a note is about. Until episodes exist, anchors point into Claude Code
/// session transcripts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum FeedbackAnchor {
    ClaudeTranscript {
        transcript_path: String,
        session_id: String,
        /// Number of human turns back from the end of the transcript.
        turns_back: u32,
    },
    Unanchored,
}

impl FeedbackAnchor {
    /// Notes with the same key are dispatched to one fixer run.
    pub fn group_key(&self) -> String {
        match self {
            FeedbackAnchor::ClaudeTranscript { session_id, .. } => format!("session:{session_id}"),
            FeedbackAnchor::Unanchored => "unanchored".to_string(),
        }
    }
}

/// Request to record a note.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewFeedback {
    pub comment: String,
    pub anchor: FeedbackAnchor,
    pub cwd: Option<String>,
    pub source: FeedbackSource,
}

/// A recorded note (FeedbackNoteContract).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeedbackNote {
    pub id: String,
    pub comment: String,
    pub anchor: FeedbackAnchor,
    pub cwd: Option<String>,
    pub source: FeedbackSource,
    pub status: FeedbackStatus,
    pub reply: Option<String>,
    pub branch: Option<String>,
    pub pr_url: Option<String>,
    /// Number of transcript entries snapshotted when the note was created.
    pub anchored_entries: u32,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateFeedbackResult {
    pub note: FeedbackNote,
    /// Non-fatal problems the user should see (e.g. transcript unreadable).
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusUpdate {
    pub id: String,
    pub status: FeedbackStatus,
    pub reply: Option<String>,
    pub branch: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListFeedback {
    pub include_closed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetFeedback {
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pong {
    pub version: String,
}

/// JSON-RPC 2.0 framing: one JSON object per line over the Unix socket.
pub mod rpc {
    use serde::{Deserialize, Serialize};
    use serde_json::Value;

    pub const VERSION: &str = "2.0";

    pub const PING: &str = "ping";
    pub const FEEDBACK_CREATE: &str = "feedback.create";
    pub const FEEDBACK_LIST: &str = "feedback.list";
    pub const FEEDBACK_GET: &str = "feedback.get";
    pub const FEEDBACK_SET_STATUS: &str = "feedback.set_status";

    pub const PARSE_ERROR: i64 = -32700;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
    pub const NOT_FOUND: i64 = -32001;

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct Request {
        pub jsonrpc: String,
        pub id: u64,
        pub method: String,
        #[serde(default)]
        pub params: Value,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct Response {
        pub jsonrpc: String,
        pub id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub result: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub error: Option<RpcError>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct RpcError {
        pub code: i64,
        pub message: String,
    }
}

/// Filesystem layout under the Noesis home directory.
pub mod paths {
    use std::io;
    use std::path::{Path, PathBuf};

    /// `$HOME`, or an error. Never falls back to a guess.
    pub fn user_home() -> io::Result<PathBuf> {
        std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))
    }

    /// `$NOESIS_HOME`, else `~/.noesis`.
    pub fn noesis_home() -> io::Result<PathBuf> {
        match std::env::var_os("NOESIS_HOME").filter(|h| !h.is_empty()) {
            Some(h) => Ok(PathBuf::from(h)),
            None => Ok(user_home()?.join(".noesis")),
        }
    }

    pub fn socket_path(home: &Path) -> PathBuf {
        home.join("noesisd.sock")
    }

    /// Notes written by clients while noesisd is unreachable.
    pub fn outbox_dir(home: &Path) -> PathBuf {
        home.join("outbox")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_round_trips_through_strings_and_serde() {
        for s in FeedbackStatus::ALL {
            assert_eq!(FeedbackStatus::parse(s.as_str()), Some(s));
            let json = serde_json::to_string(&s).unwrap();
            assert_eq!(json, format!("\"{}\"", s.as_str()));
        }
        assert_eq!(FeedbackStatus::parse("done"), None);
    }

    #[test]
    fn anchor_serializes_with_kind_tag() {
        let a = FeedbackAnchor::ClaudeTranscript {
            transcript_path: "/t.jsonl".into(),
            session_id: "s1".into(),
            turns_back: 2,
        };
        let v = serde_json::to_value(&a).unwrap();
        assert_eq!(v["kind"], "claude-transcript");
        assert_eq!(a.group_key(), "session:s1");
        assert_eq!(FeedbackAnchor::Unanchored.group_key(), "unanchored");
    }
}
