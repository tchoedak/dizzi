//! JSON-RPC request handling for DizzidEntry. Parses, validates, delegates.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc::Sender;
use std::sync::Arc;

use anyhow::Result;
use dizzi_contracts::rpc::{self, Request, Response, RpcError};
use dizzi_contracts::{
    CloseIntention, CreateFeedbackResult, FeedbackAnchor, FeedbackStatus, GateReportRequest,
    GetFeedback, HookContext, IntentionReportRequest, JudgeRequest, ListEpisodes, ListFeedback,
    ListIntentions, ListMemories, MemoryRef, MemoryReportRequest, NewFeedback, NewIntention,
    NewMemory, Pong, ReviewReportRequest, ReviewRequested, SessionStarted, SleepRequest,
    StatusUpdate, StopRequested, ToolEnded,
};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::episodes::EpisodeService;
use crate::feedback::dispatch::snapshot_path;
use crate::intentions::IntentionService;
use crate::log;
use crate::memory::MemoryService;
use crate::notices::FIXER_OFF;
use crate::review::ReviewService;
use crate::sleep::SleepService;
use crate::sources::claude_transcript::{read_last_turns, render};
use crate::store::feedback::FeedbackStore;
use crate::util::write_private;

#[derive(Clone)]
pub struct Ctx {
    pub store: Arc<FeedbackStore>,
    pub wake: Sender<()>,
    pub episodes: Arc<EpisodeService>,
    pub memory: Arc<MemoryService>,
    pub sleep: Arc<SleepService>,
    pub review: Arc<ReviewService>,
    pub intentions: Arc<IntentionService>,
    /// From `notices::startup`, for `dizzi status`.
    pub notices: Arc<Vec<String>>,
}

pub fn handle_conn(stream: UnixStream, ctx: &Ctx) {
    let mut writer = match stream.try_clone() {
        Ok(w) => w,
        Err(e) => {
            log!("connection clone failed: {e}");
            return;
        }
    };
    for line in BufReader::new(stream).lines() {
        let line = match line {
            Ok(l) => l,
            Err(e) => {
                log!("connection read error: {e}");
                return;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let resp = handle_line(&line, ctx);
        let mut out = match serde_json::to_string(&resp) {
            Ok(s) => s,
            Err(e) => {
                log!("encode response failed: {e}");
                return;
            }
        };
        out.push('\n');
        if let Err(e) = writer.write_all(out.as_bytes()) {
            log!("connection write error: {e}");
            return;
        }
    }
}

pub fn handle_line(line: &str, ctx: &Ctx) -> Response {
    let req: Request = match serde_json::from_str(line) {
        Ok(r) => r,
        Err(e) => return error(0, rpc::PARSE_ERROR, format!("invalid request: {e}")),
    };
    let id = req.id;
    let result = match req.method.as_str() {
        rpc::PING => to_value(Pong {
            version: env!("CARGO_PKG_VERSION").into(),
            pid: std::process::id(),
            notices: ctx.notices.to_vec(),
        }),
        rpc::FEEDBACK_CREATE => params::<NewFeedback>(&req.params)
            .and_then(|p| create_feedback(ctx, p).map_err(internal))
            .and_then(to_value),
        rpc::FEEDBACK_LIST => params::<ListFeedback>(&req.params)
            .and_then(|p| ctx.store.list(p.include_closed).map_err(internal))
            .and_then(to_value),
        rpc::FEEDBACK_GET => params::<GetFeedback>(&req.params).and_then(|p| {
            match ctx.store.get(&p.id).map_err(internal)? {
                Some(n) => to_value(n),
                None => Err((rpc::NOT_FOUND, format!("no feedback note with id {}", p.id))),
            }
        }),
        rpc::FEEDBACK_SET_STATUS => params::<StatusUpdate>(&req.params)
            .and_then(|u| set_status(ctx, &u).map_err(internal))
            .and_then(to_value),
        rpc::SESSION_START => params::<SessionStarted>(&req.params)
            .map(|p| session_start(ctx, &p))
            .and_then(to_value),
        rpc::EPISODE_END => params::<ToolEnded>(&req.params)
            .and_then(|p| tool_ended(ctx, p).map_err(internal))
            .and_then(to_value),
        rpc::SESSION_STOP => params::<StopRequested>(&req.params)
            .and_then(|p| {
                // Intentions are read whatever the gate decides: a blocked
                // turn repeats its message, and duplicates are skipped.
                ctx.intentions.on_stop(&p);
                ctx.episodes.stop(&p).map_err(internal)
            })
            .and_then(to_value),
        rpc::INTENTION_ADD => params::<NewIntention>(&req.params)
            .and_then(|p| ctx.intentions.add(&p).map_err(internal))
            .and_then(to_value),
        rpc::INTENTION_LIST => params::<ListIntentions>(&req.params)
            .and_then(|p| ctx.intentions.list(&p).map_err(internal))
            .and_then(to_value),
        rpc::INTENTION_CLOSE => params::<CloseIntention>(&req.params).and_then(|p| {
            match ctx.intentions.close(&p).map_err(internal)? {
                Some(i) => to_value(i),
                None => Err((rpc::NOT_FOUND, format!("no open intention {}", p.id))),
            }
        }),
        rpc::INTENTION_JUDGE => params::<JudgeRequest>(&req.params)
            .and_then(|p| ctx.intentions.judge(&p).map_err(internal))
            .and_then(to_value),
        rpc::INTENTION_REPORT => params::<IntentionReportRequest>(&req.params)
            .and_then(|p| ctx.intentions.report(p.since).map_err(internal))
            .and_then(to_value),
        rpc::EPISODE_LIST => params::<ListEpisodes>(&req.params)
            .and_then(|p| ctx.episodes.list(&p).map_err(internal))
            .and_then(to_value),
        rpc::GATE_REPORT => params::<GateReportRequest>(&req.params)
            .and_then(|p| ctx.episodes.report(&p).map_err(internal))
            .and_then(to_value),
        rpc::MEMORY_ADD => params::<NewMemory>(&req.params)
            .and_then(|p| ctx.memory.add(&p).map_err(internal))
            .and_then(to_value),
        rpc::MEMORY_LIST => params::<ListMemories>(&req.params)
            .and_then(|p| ctx.memory.list(&p).map_err(internal))
            .and_then(to_value),
        rpc::MEMORY_GET => params::<MemoryRef>(&req.params).and_then(|p| {
            match ctx.memory.get(&p.id).map_err(internal)? {
                Some(m) => to_value(m),
                None => Err((rpc::NOT_FOUND, format!("no memory with id {}", p.id))),
            }
        }),
        rpc::MEMORY_REPORT => params::<MemoryReportRequest>(&req.params)
            .and_then(|p| ctx.sleep.report(&p).map_err(internal))
            .and_then(to_value),
        rpc::REVIEW_TURN => params::<ReviewRequested>(&req.params)
            .and_then(|p| ctx.review.turn(&p).map_err(internal))
            .and_then(to_value),
        rpc::REVIEW_REPORT => params::<ReviewReportRequest>(&req.params)
            .and_then(|p| ctx.review.report(p.since).map_err(internal))
            .and_then(to_value),
        rpc::MEMORY_SLEEP => params::<SleepRequest>(&req.params)
            .and_then(|p| ctx.sleep.run(&p).map_err(internal))
            .and_then(to_value),
        rpc::MEMORY_REJECT => params::<MemoryRef>(&req.params).and_then(|p| {
            match ctx.memory.reject(&p.id).map_err(internal)? {
                Some(m) => to_value(m),
                None => Err((rpc::NOT_FOUND, format!("no memory with id {}", p.id))),
            }
        }),
        other => Err((rpc::METHOD_NOT_FOUND, format!("unknown method {other}"))),
    };
    match result {
        Ok(v) => Response {
            jsonrpc: rpc::VERSION.into(),
            id,
            result: Some(v),
            error: None,
        },
        Err((code, message)) => error(id, code, message),
    }
}

/// Records the episode, then adds any memory attached to the places the
/// call walked into, after the episode's own context.
fn tool_ended(ctx: &Ctx, t: ToolEnded) -> Result<HookContext> {
    // The episode first, so an edit of the place counts as before the
    // memory arrived.
    let episode = ctx.episodes.tool_ended(t.clone())?;
    let memory = ctx.memory.on_tool_ended(&t);
    let intentions = ctx.intentions.on_tool_ended(&t);
    Ok(HookContext {
        context: join([episode.context, memory, intentions]),
    })
}

fn session_start(ctx: &Ctx, s: &SessionStarted) -> HookContext {
    let episodes = ctx.episodes.session_start(s).context;
    HookContext {
        context: join([episodes, ctx.intentions.session_start(s)]),
    }
}

/// Context blocks in order, blank-line separated.
fn join<const N: usize>(parts: [Option<String>; N]) -> Option<String> {
    let parts: Vec<String> = parts.into_iter().flatten().collect();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

type RpcResult<T> = std::result::Result<T, (i64, String)>;

fn params<T: DeserializeOwned>(v: &Value) -> RpcResult<T> {
    serde_json::from_value(v.clone()).map_err(|e| (rpc::INVALID_PARAMS, e.to_string()))
}

fn to_value<T: serde::Serialize>(t: T) -> RpcResult<Value> {
    serde_json::to_value(t).map_err(|e| (rpc::INTERNAL_ERROR, e.to_string()))
}

fn internal(e: anyhow::Error) -> (i64, String) {
    (rpc::INTERNAL_ERROR, format!("{e:#}"))
}

fn error(id: u64, code: i64, message: String) -> Response {
    Response {
        jsonrpc: rpc::VERSION.into(),
        id,
        result: None,
        error: Some(RpcError { code, message }),
    }
}

/// Records a note, snapshotting anchored events now (later turns must not
/// leak into "what just happened").
pub fn create_feedback(ctx: &Ctx, mut new: NewFeedback) -> Result<CreateFeedbackResult> {
    new.comment = new.comment.trim().to_string();
    anyhow::ensure!(!new.comment.is_empty(), "feedback comment is empty");
    let id = FeedbackStore::generate_id();
    let mut warnings = Vec::new();
    let anchored = match &new.anchor {
        FeedbackAnchor::ClaudeTranscript {
            transcript_path,
            turns_back,
            ..
        } => match read_last_turns(Path::new(transcript_path), *turns_back) {
            Ok(slice) => {
                if slice.unparsable_lines > 0 {
                    warnings.push(format!(
                        "{} transcript line(s) were not valid JSON",
                        slice.unparsable_lines
                    ));
                }
                if slice.entries.is_empty() {
                    warnings.push("no events found in the transcript".into());
                }
                write_private(&snapshot_path(&ctx.store, &id)?, &render(&slice.entries))?;
                slice.entries.len() as u32
            }
            Err(e) => {
                warnings.push(format!("could not read transcript: {e:#}"));
                0
            }
        },
        FeedbackAnchor::Unanchored => {
            warnings.push("note is unanchored (no session events attached)".into());
            0
        }
    };
    let note = ctx.store.insert(&id, &new, anchored)?;
    if ctx.wake.send(()).is_err() {
        if ctx.notices.iter().any(|n| n == FIXER_OFF) {
            warnings.push(FIXER_OFF.into());
            log!("{id} waits: the feedback fixer is off");
        } else {
            warnings.push("dispatcher is not running; note will wait".into());
            log!("dispatcher wake failed for {id}");
        }
    }
    log!("recorded {id} ({anchored} events)");
    Ok(CreateFeedbackResult { note, warnings })
}

fn set_status(ctx: &Ctx, u: &StatusUpdate) -> Result<dizzi_contracts::FeedbackNote> {
    let note = ctx.store.update(u, None)?;
    if u.status == FeedbackStatus::New {
        ctx.wake.send(()).ok();
    }
    Ok(note)
}
