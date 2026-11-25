//! The loop's link to noesisd: the same RPCs the Claude Code hooks send, so
//! every mechanism (episodes, predictions, the evidence gate, memory,
//! intentions, review) works in noesis's own loop unchanged. noesisd being
//! down is reported once and the session goes on without it, as with the
//! hooks.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use noesis_client::{ClientError, DaemonClient};
use noesis_contracts::{
    rpc, HookContext, ReviewOutcome, ReviewRequested, SessionStarted, StopDecision, StopRequested,
    ToolEnded,
};

pub trait Harness: Send + Sync {
    /// Context for the system prompt.
    fn session_start(&self, s: &SessionStarted) -> Option<String>;
    /// Context to add after the tool's result.
    fn tool_ended(&self, t: &ToolEnded) -> Option<String>;
    /// `Some(reason)` blocks the stop.
    fn stop(&self, s: &StopRequested) -> Option<String>;
    /// Waits for the review; `Some(findings)` wakes the session.
    fn review(&self, r: &ReviewRequested) -> Option<String>;
}

/// No noesisd at all (`--no-daemon`).
pub struct Detached;

impl Harness for Detached {
    fn session_start(&self, _: &SessionStarted) -> Option<String> {
        None
    }
    fn tool_ended(&self, _: &ToolEnded) -> Option<String> {
        None
    }
    fn stop(&self, _: &StopRequested) -> Option<String> {
        None
    }
    fn review(&self, _: &ReviewRequested) -> Option<String> {
        None
    }
}

pub struct Daemon {
    client: DaemonClient,
    review_client: DaemonClient,
    warned: AtomicBool,
}

impl Daemon {
    pub fn new(client: DaemonClient) -> Self {
        Self {
            review_client: client.clone().with_timeout(Duration::from_secs(590)),
            client,
            warned: AtomicBool::new(false),
        }
    }

    fn call<P: serde::Serialize, R: serde::de::DeserializeOwned>(
        &self,
        client: &DaemonClient,
        method: &str,
        params: &P,
    ) -> Option<R> {
        match client.call(method, params) {
            Ok(r) => Some(r),
            Err(ClientError::Unreachable { .. }) => {
                if !self.warned.swap(true, Ordering::Relaxed) {
                    eprintln!(
                        "noesis: noesisd is not running ({}); this session runs without episodes, the gate, memory, intentions or review",
                        client.socket().display()
                    );
                }
                None
            }
            Err(e) => {
                eprintln!("noesis: {method} failed: {e}");
                None
            }
        }
    }
}

impl Harness for Daemon {
    fn session_start(&self, s: &SessionStarted) -> Option<String> {
        self.call::<_, HookContext>(&self.client, rpc::SESSION_START, s)
            .and_then(|h| h.context)
    }
    fn tool_ended(&self, t: &ToolEnded) -> Option<String> {
        self.call::<_, HookContext>(&self.client, rpc::EPISODE_END, t)
            .and_then(|h| h.context)
    }
    fn stop(&self, s: &StopRequested) -> Option<String> {
        self.call::<_, StopDecision>(&self.client, rpc::SESSION_STOP, s)
            .and_then(|d| d.block_reason)
    }
    fn review(&self, r: &ReviewRequested) -> Option<String> {
        self.call::<_, ReviewOutcome>(&self.review_client, rpc::REVIEW_TURN, r)
            .and_then(|o| o.wake)
    }
}
