//! AgentLoop (Phase 2 tracer bullet, D3): one session with the model. Each
//! human prompt runs a turn: request, run the tools the model asks for,
//! answer with their results, until it ends its turn and noesisd's gate
//! lets it stop. History is append-only.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use anyhow::Result;
use noesis_contracts::{ReviewRequested, SessionStarted, StopRequested, ToolEnded};
use serde_json::{json, Value};

use crate::api::{request, supports_turn_scoped_system, web_tools, Model, Settings, Usage};
use crate::gating::OutputGate;
use crate::harness::Harness;
use crate::header::{self, Body, Ledger};
use crate::history::History;
use crate::nap;
use crate::resume::Resumed;
use crate::sse::Shown;
use crate::tools::{definitions, Workspace};
use crate::transcript::Transcript;

/// Model requests in one turn before the loop stops it.
pub const MAX_STEPS: usize = 200;
/// Characters of a tool's result echoed to the terminal.
const ECHO_CHARS: usize = 200;

/// What the model is told after the human interrupts a turn.
pub const INTERRUPTED: &str = "[The human interrupted this turn. Whatever you were writing or running was stopped; anything not shown above never happened. Wait for their next message.]";

pub const BASE_SYSTEM: &str = "You are noesis, a coding agent working in a repository on the user's machine. You act on the workspace through four tools: read_file, write_file, edit_file and bash (sandboxed: it can write only inside the workspace and temporary directories). When web_search and web_fetch are offered, use them for what the workspace cannot tell you: current documentation, release notes, error messages from outside the code.

Work like a careful senior engineer:
- Read the relevant code before changing it, and keep changes to what the task needs.
- After changing code, run the checks that prove the change (tests, build, type check) and report what they showed.
- If you could not verify something, say so plainly; never claim success you did not observe.
- If the request is ambiguous in a way that changes the work, ask before starting.
- End your turn with a short report: what you changed, what you ran and its result, and anything left open.";

/// Characters of a repository's agent instructions put in the system prompt.
pub const MAX_INSTRUCTIONS_CHARS: usize = 20_000;

/// The repository's instructions for agents, as Claude Code and Codex read
/// them: `AGENTS.md`, else `CLAUDE.md`, at the workspace root. A line that is
/// only `@<path>` is replaced by that file, one level deep. A file that cannot
/// be read is named in place of its content, not skipped silently.
pub fn project_instructions(root: &std::path::Path) -> Option<(String, String)> {
    let name = ["AGENTS.md", "CLAUDE.md"]
        .into_iter()
        .find(|n| root.join(n).is_file())?;
    let text = std::fs::read_to_string(root.join(name)).ok()?;
    let mut out = String::new();
    for line in text.lines() {
        match line
            .trim()
            .strip_prefix('@')
            .filter(|p| !p.is_empty() && !p.contains(' '))
        {
            Some(include) => match std::fs::read_to_string(root.join(include)) {
                Ok(t) => out.push_str(&t),
                Err(e) => out.push_str(&format!("[{include} could not be read: {e}]")),
            },
            None => out.push_str(line),
        }
        out.push('\n');
    }
    let total = out.chars().count();
    if total > MAX_INSTRUCTIONS_CHARS {
        out = out.chars().take(MAX_INSTRUCTIONS_CHARS).collect();
        out.push_str(&format!(
            "\n[cut at {MAX_INSTRUCTIONS_CHARS} of {total} characters; read {name} for the rest]"
        ));
    }
    Some((name.to_string(), out))
}

/// Where a turn's input came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    Human,
    /// A review's findings: a continuation, as Claude Code's wake is.
    Review,
}

/// How a turn ended.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnEnd {
    pub text: String,
    pub prompt_id: String,
    pub stop_reason: String,
    pub usage: Usage,
    pub gate_blocks: u32,
}

pub struct Agent {
    model: Arc<dyn Model>,
    harness: Arc<dyn Harness>,
    pub workspace: Workspace,
    pub settings: Settings,
    pub session_id: String,
    transcript: Transcript,
    system: String,
    history: History,
    pub total: Usage,
    out: Box<dyn Write + Send>,
    /// What the workspace header is rendered from.
    ledger: Ledger,
    /// Send the workspace header before each request (1.1). The ablation
    /// flag: `noesis run --no-header`.
    pub header: bool,
    /// What of each tool output enters the conversation (8.2, 8.3).
    pub gate: OutputGate,
    /// The ablation flag: `noesis run --no-gating`.
    pub gating: bool,
    /// Context, in tokens, at which the session naps (13.3); `None` never
    /// does (`noesis run --no-nap`).
    pub nap_at: Option<u64>,
}

/// Shows a streaming response as it arrives: text as it is written,
/// thinking and tool calls as one marker line each. `open_line` is whether
/// text left the cursor mid-line.
fn show(out: &mut Box<dyn Write + Send>, open_line: &mut bool, s: Shown) {
    let line = |out: &mut Box<dyn Write + Send>, open: &mut bool, l: &str| {
        if *open {
            let _ = writeln!(out);
            *open = false;
        }
        let _ = writeln!(out, "{l}");
    };
    match s {
        Shown::Text(t) => {
            let _ = write!(out, "{t}");
            *open_line = !t.is_empty() || *open_line;
        }
        // Text blocks in a row (an answer with citations is several) run
        // on as one; whatever comes next starts its own line.
        Shown::ServerCall(name, what) => line(
            out,
            open_line,
            &format!(
                "  · {name} {}",
                what.chars().take(ECHO_CHARS).collect::<String>()
            ),
        ),
        Shown::Thinking => line(out, open_line, "[thinking]"),
        Shown::Tool(name) => line(out, open_line, &format!("[tool: {name}]")),
        Shown::Retry(why) => line(
            out,
            open_line,
            &format!("[noesis: the response stream broke ({why}); sending the request again]"),
        ),
    }
    let _ = out.flush();
}

impl Agent {
    pub fn new(
        model: Arc<dyn Model>,
        harness: Arc<dyn Harness>,
        workspace: Workspace,
        settings: Settings,
        transcript_dir: &std::path::Path,
        out: Box<dyn Write + Send>,
    ) -> Result<Self> {
        let session_id = uuid::Uuid::new_v4().to_string();
        let mut transcript = Transcript::create(transcript_dir, &session_id)?;
        let context = harness.session_start(&SessionStarted {
            session_id: session_id.clone(),
            cwd: Some(workspace.root.display().to_string()),
        });
        let mut system = format!(
            "{BASE_SYSTEM}\n\nThe workspace root is {}.",
            workspace.root.display()
        );
        if let Some((name, text)) = project_instructions(&workspace.root) {
            system.push_str(&format!(
                "\n\nThe repository's instructions for agents ({name}):\n\n{text}"
            ));
        }
        if let Some(c) = context {
            system.push_str("\n\n");
            system.push_str(&c);
        }
        transcript.session(&system, &settings, &workspace.root)?;
        let history = History::new(supports_turn_scoped_system(&settings.model));
        Ok(Self {
            model,
            harness,
            workspace,
            settings,
            session_id,
            transcript,
            system,
            history,
            total: Usage::default(),
            out,
            ledger: Ledger::default(),
            header: true,
            gate: OutputGate::default(),
            gating: true,
            nap_at: Some(nap::DEFAULT_NAP_AT),
        })
    }

    /// Continues a session from its transcript (`noesis run --resume`):
    /// the same id, system prompt and history, appending to the same file.
    /// noesisd is not told the session started again, since its context is
    /// already in the recorded system prompt. The output gate starts empty,
    /// so a file read before the resume is shown whole once more.
    pub fn resume(
        model: Arc<dyn Model>,
        harness: Arc<dyn Harness>,
        workspace: Workspace,
        r: Resumed,
        transcript_dir: &std::path::Path,
        out: Box<dyn Write + Send>,
    ) -> Result<Self> {
        if std::path::Path::new(&r.cwd) != workspace.root {
            anyhow::bail!(
                "session {} ran in {}; resume it from there",
                r.session_id,
                r.cwd
            );
        }
        let transcript = Transcript::create(transcript_dir, &r.session_id)?;
        Ok(Self {
            model,
            harness,
            workspace,
            settings: r.settings,
            session_id: r.session_id,
            transcript,
            system: r.system,
            history: r.history,
            total: r.total,
            out,
            ledger: r.ledger,
            header: true,
            gate: OutputGate::default(),
            gating: true,
            nap_at: Some(nap::DEFAULT_NAP_AT),
        })
    }

    pub fn transcript_path(&self) -> std::path::PathBuf {
        self.transcript.path().to_path_buf()
    }

    fn say(&mut self, s: &str) {
        // (Model text is shown as it streams, by `show`.)
        let _ = writeln!(self.out, "{s}");
        let _ = self.out.flush();
    }

    fn push_human(&mut self, prompt_id: &str, text: &str) -> Result<()> {
        self.history.human(text);
        self.transcript.human(prompt_id, text)
    }

    fn push_meta(&mut self, prompt_id: &str, content: Vec<Value>) -> Result<()> {
        let sent = self.history.meta(content);
        self.transcript.meta(prompt_id, &sent)
    }

    /// The workspace header for the next request: a turn-scoped system
    /// message where the model has them, so only the newest copy renders and
    /// earlier ones stay in place at no cost; elsewhere a text block at the
    /// end of the user message.
    fn push_header(&mut self, prompt_id: &str) -> Result<()> {
        let body = Body::gather(&self.workspace.root, self.workspace.sandbox);
        let text = header::render(&self.ledger, &body);
        self.history.header(&text)?;
        self.transcript.header(prompt_id, &text, &self.ledger)
    }

    /// Runs one turn to its end.
    pub fn turn(&mut self, input: &str, origin: Origin) -> Result<TurnEnd> {
        let prompt_id = uuid::Uuid::new_v4().to_string();
        // A review's wake continues the session, as Claude Code's does.
        let mut stop_hook_active = origin == Origin::Review;
        match origin {
            Origin::Human => self.ledger.human_turn(input),
            Origin::Review => self.ledger.review_turn(),
        }
        match origin {
            Origin::Human => self.push_human(&prompt_id, input)?,
            Origin::Review => {
                self.push_meta(&prompt_id, vec![json!({"type": "text", "text": input})])?
            }
        }
        let mut usage = Usage::default();
        let mut gate_blocks = 0;
        let mut tools = definitions();
        if self.settings.web {
            tools
                .as_array_mut()
                .expect("the tool list")
                .extend(web_tools());
        }
        // The last response paused in the API's own tool loop (web search):
        // it is sent back as it is, with no message after it, and the API
        // resumes it.
        let mut paused = false;
        for _ in 0..MAX_STEPS {
            if !paused
                && nap::due(&self.ledger, self.nap_at)
                && !self.nap(&prompt_id, &tools, &mut usage)?
            {
                return self.interrupted(&prompt_id, vec![], usage, gate_blocks);
            }
            self.ledger.request();
            if self.header && !paused {
                self.push_header(&prompt_id)?;
            }
            if self.workspace.interrupt.raised() {
                return self.interrupted(&prompt_id, vec![], usage, gate_blocks);
            }
            let body = request(
                &self.settings,
                &self.system,
                &tools,
                self.history.messages(),
            );
            let Some(resp) = self.ask(body)? else {
                return self.interrupted(&prompt_id, vec![], usage, gate_blocks);
            };
            let u = Usage::of(&resp);
            self.ledger.context(Usage::context_of(&resp));
            usage.add(u);
            self.total.add(u);
            let content = resp["content"].clone();
            let blocks = content.as_array().cloned().unwrap_or_default();
            self.transcript.assistant(&prompt_id, &resp)?;
            self.history.assistant(content);
            let calls: Vec<&Value> = blocks.iter().filter(|b| b["type"] == "tool_use").collect();
            let stop = resp["stop_reason"].as_str().unwrap_or("").to_string();
            paused = stop == "pause_turn";
            let text: String = blocks
                .iter()
                .filter(|b| b["type"] == "text")
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n");
            match stop.as_str() {
                "pause_turn" => {}
                "tool_use" => {
                    let mut results = Vec::new();
                    let mut notes = Vec::new();
                    for call in calls {
                        if self.workspace.interrupt.raised() {
                            results.push(json!({"type": "tool_result", "tool_use_id": call["id"],
                                "content": "not run: the human interrupted the turn", "is_error": true}));
                            continue;
                        }
                        let (r, note) = self.run_tool(&prompt_id, call);
                        results.push(r);
                        notes.extend(note);
                    }
                    if self.workspace.interrupt.raised() {
                        for n in notes {
                            results.push(json!({"type": "text", "text": n}));
                        }
                        return self.interrupted(&prompt_id, results, usage, gate_blocks);
                    }
                    for n in notes {
                        results.push(json!({"type": "text", "text": n}));
                    }
                    self.push_meta(&prompt_id, results)?;
                }
                "max_tokens" if !calls.is_empty() => {
                    // A call cut off mid-input is never run.
                    let results = self
                        .history
                        .unanswered()
                        .into_iter()
                        .map(|id| json!({"type": "tool_result", "tool_use_id": id, "is_error": true,
                            "content": "not run: your output hit max_tokens before this call was complete; make the call again in smaller steps"}))
                        .collect();
                    self.push_meta(&prompt_id, results)?;
                }
                "refusal" => {
                    self.say("noesis: the model declined this request (refusal); its tool calls were not run.");
                    return Ok(TurnEnd {
                        text,
                        prompt_id,
                        stop_reason: stop,
                        usage,
                        gate_blocks,
                    });
                }
                _ => {
                    let reason = self.harness.stop(&StopRequested {
                        session_id: self.session_id.clone(),
                        prompt_id: Some(prompt_id.clone()),
                        stop_hook_active,
                        last_message: Some(text.clone()),
                        cwd: Some(self.workspace.root.display().to_string()),
                    });
                    match reason {
                        Some(r) if !stop_hook_active => {
                            gate_blocks += 1;
                            self.say(&format!("noesis gate: {r}"));
                            stop_hook_active = true;
                            self.push_meta(
                                &prompt_id,
                                vec![json!({"type": "text", "text": format!("Stop hook feedback (noesis evidence gate): {r}")})],
                            )?;
                        }
                        _ => {
                            return Ok(TurnEnd {
                                text,
                                prompt_id,
                                stop_reason: stop,
                                usage,
                                gate_blocks,
                            });
                        }
                    }
                }
            }
        }
        self.say(&format!(
            "noesis: stopped the turn after {MAX_STEPS} model requests"
        ));
        Ok(TurnEnd {
            text: String::new(),
            prompt_id,
            stop_reason: "max_steps".into(),
            usage,
            gate_blocks,
        })
    }

    /// A nap (inspiration 13.3): the model writes a checkpoint, with the
    /// header in view, and the conversation starts over from it. The
    /// checkpoint request extends the history as it is, so it reads all of
    /// it from the cache; any calls it makes are not run. The output gate
    /// starts empty, since nothing it would point back to is in view.
    /// Returns false if the human interrupted it.
    fn nap(&mut self, prompt_id: &str, tools: &Value, usage: &mut Usage) -> Result<bool> {
        let context = self.ledger.context_tokens;
        self.say(&format!(
            "noesis: the context reached {context} tokens; napping (a checkpoint, then a fresh conversation)"
        ));
        self.ledger.request();
        let mut text = nap::checkpoint_request(context);
        if self.header {
            let body = Body::gather(&self.workspace.root, self.workspace.sandbox);
            text = format!("{}\n\n{text}", header::render(&self.ledger, &body));
        }
        self.history.header(&text)?;
        self.transcript.header(prompt_id, &text, &self.ledger)?;
        if self.workspace.interrupt.raised() {
            return Ok(false);
        }
        let body = request(&self.settings, &self.system, tools, self.history.messages());
        let Some(resp) = self.ask(body)? else {
            return Ok(false);
        };
        let u = Usage::of(&resp);
        usage.add(u);
        self.total.add(u);
        self.transcript.assistant(prompt_id, &resp)?;
        let checkpoint: String = resp["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if checkpoint.trim().is_empty() {
            self.say(&format!(
                "noesis: the model wrote no checkpoint (stop reason {}); napping without one",
                resp["stop_reason"]
            ));
        }
        self.history = History::new(supports_turn_scoped_system(&self.settings.model));
        self.gate = OutputGate::default();
        self.transcript.nap(prompt_id, context)?;
        self.ledger.context(0);
        let wake = nap::wake(&self.ledger, context, &checkpoint);
        self.push_meta(prompt_id, vec![json!({"type": "text", "text": wake})])?;
        self.say("noesis: napped; continuing from the checkpoint");
        Ok(true)
    }

    /// One model request, shown as it streams. It runs on its own thread so
    /// an interrupt returns at once (`None`) even while the API is silent;
    /// the request then stops at its next event and closes the connection.
    fn ask(&mut self, body: Value) -> Result<Option<Value>> {
        enum Msg {
            Shown(Shown),
            Done(Result<Value>),
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let model = self.model.clone();
        let worker_stop = stop.clone();
        thread::spawn(move || {
            let shown = tx.clone();
            let r = model.send(&body, &worker_stop, &mut |s| {
                let _ = shown.send(Msg::Shown(s));
            });
            let _ = tx.send(Msg::Done(r));
        });
        let mut open_line = false;
        let end = loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(Msg::Shown(s)) => show(&mut self.out, &mut open_line, s),
                Ok(Msg::Done(r)) => break r.map(Some),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if self.workspace.interrupt.raised() {
                        stop.store(true, Ordering::SeqCst);
                        break Ok(None);
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    break Err(anyhow::anyhow!("the model request ended without an answer"))
                }
            }
        };
        if open_line {
            let _ = writeln!(self.out);
        }
        end
    }

    /// Ends a turn the human interrupted: the results of the calls that ran
    /// (any left get "not run"), then a note, so the model knows its last
    /// response, or the rest of it, never arrived.
    fn interrupted(
        &mut self,
        prompt_id: &str,
        mut content: Vec<Value>,
        usage: Usage,
        gate_blocks: u32,
    ) -> Result<TurnEnd> {
        content.push(json!({"type": "text", "text": INTERRUPTED}));
        self.push_meta(prompt_id, content)?;
        self.workspace.interrupt.clear();
        self.say("noesis: interrupted");
        Ok(TurnEnd {
            text: String::new(),
            prompt_id: prompt_id.to_string(),
            stop_reason: "interrupted".into(),
            usage,
            gate_blocks,
        })
    }

    /// Runs one call; returns its result block and any context noesisd adds.
    fn run_tool(&mut self, prompt_id: &str, call: &Value) -> (Value, Option<String>) {
        let id = call["id"].as_str().unwrap_or_default().to_string();
        let name = call["name"].as_str().unwrap_or_default();
        let input = &call["input"];
        let label = match name {
            "bash" => input["command"].as_str().unwrap_or_default().to_string(),
            _ => input["path"].as_str().unwrap_or_default().to_string(),
        };
        // Shown before it runs, so the human sees what an interrupt would stop.
        self.say(&format!("  · {name} {label}"));
        let started = std::time::Instant::now();
        let o = self.workspace.run(name, input);
        if o.is_error {
            let first: String = o
                .content
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or_default()
                .chars()
                .take(ECHO_CHARS)
                .collect();
            self.say(&format!("    [error] {first}"));
        }
        let mut seen = o.host_input.clone();
        if let Some(rel) = o.host_input["file_path"].as_str().and_then(|p| {
            std::path::Path::new(p)
                .strip_prefix(&self.workspace.root)
                .ok()
        }) {
            seen["file_path"] = json!(rel.display().to_string());
        }
        self.ledger
            .call(&o.host_tool, &seen, o.is_error, o.exit_code, &o.content);
        let note = self.harness.tool_ended(&ToolEnded {
            session_id: self.session_id.clone(),
            prompt_id: Some(prompt_id.to_string()),
            tool_use_id: id.clone(),
            tool_name: o.host_tool.clone(),
            tool_input: o.host_input.clone(),
            outcome: if o.is_error {
                "fail".into()
            } else {
                "ok".into()
            },
            exit_code: o.exit_code,
            output_tail: o
                .content
                .chars()
                .rev()
                .take(4000)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect(),
            duration_ms: Some(started.elapsed().as_millis() as u64),
            cwd: Some(self.workspace.root.display().to_string()),
            transcript_path: Some(self.transcript.path().display().to_string()),
            host: Some("noesis".into()),
        });
        // The gate changes only the model's copy: noesisd and the header
        // saw the raw output above.
        let content = if self.gating {
            let file = o.host_input["file_path"].as_str();
            let a = self
                .gate
                .admit(self.ledger.step, name, input, file, &o.content, o.is_error);
            if let Some(rule) = a.rule {
                if let Err(e) = self.transcript.gated(
                    prompt_id,
                    &id,
                    rule.as_str(),
                    o.content.chars().count(),
                    a.content.chars().count(),
                ) {
                    self.say(&format!("noesis: could not record a gated output: {e:#}"));
                }
            }
            a.content
        } else {
            o.content.clone()
        };
        (
            json!({"type": "tool_result", "tool_use_id": id, "content": content, "is_error": o.is_error}),
            note,
        )
    }

    /// The review request for a finished turn. Its last stop's
    /// `stop_hook_active`, as Claude Code sends it: set for a woken turn or
    /// one the gate blocked, so noesisd can link a woken turn as a fix.
    pub fn review_request(&self, end: &TurnEnd, origin: &Origin) -> ReviewRequested {
        ReviewRequested {
            session_id: self.session_id.clone(),
            prompt_id: Some(end.prompt_id.clone()),
            stop_hook_active: *origin == Origin::Review || end.gate_blocks > 0,
            last_message: Some(end.text.clone()),
            cwd: Some(self.workspace.root.display().to_string()),
            transcript_path: Some(self.transcript.path().display().to_string()),
        }
    }

    pub fn harness(&self) -> Arc<dyn Harness> {
        self.harness.clone()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use noesis_contracts::SessionStarted;

    /// Answers requests from a script and keeps every request body.
    struct Scripted {
        replies: Mutex<Vec<Value>>,
        seen: Mutex<Vec<Value>>,
    }

    impl Scripted {
        fn new(replies: Vec<Value>) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(replies.into_iter().rev().collect()),
                seen: Mutex::new(Vec::new()),
            })
        }
    }

    impl Model for Scripted {
        /// Each reply goes through the event stream the API would send for
        /// it, so these tests exercise the streaming path too.
        fn send(
            &self,
            body: &Value,
            _stop: &AtomicBool,
            on: &mut dyn FnMut(Shown),
        ) -> Result<Value> {
            self.seen.lock().unwrap().push(body.clone());
            let reply = self
                .replies
                .lock()
                .unwrap()
                .pop()
                .ok_or_else(|| anyhow::anyhow!("script ran out"))?;
            crate::sse::decode(&crate::sse::encode(&reply), on)
        }
    }

    #[derive(Default)]
    struct Recorder {
        tools: Mutex<Vec<ToolEnded>>,
        stops: Mutex<Vec<StopRequested>>,
        block_first: bool,
    }

    impl Harness for Recorder {
        fn session_start(&self, _: &SessionStarted) -> Option<String> {
            Some("noesis: write predict: lines".into())
        }
        fn tool_ended(&self, t: &ToolEnded) -> Option<String> {
            self.tools.lock().unwrap().push(t.clone());
            Some("noesis memory: a note".into())
        }
        fn stop(&self, s: &StopRequested) -> Option<String> {
            let mut stops = self.stops.lock().unwrap();
            stops.push(s.clone());
            (self.block_first && stops.len() == 1).then(|| "run the tests".to_string())
        }
        fn review(&self, _: &ReviewRequested) -> Option<String> {
            None
        }
    }

    fn reply(stop: &str, content: Value) -> Value {
        json!({"stop_reason": stop, "content": content,
            "usage": {"input_tokens": 10, "output_tokens": 5, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}})
    }

    fn agent(model: Arc<Scripted>, harness: Arc<Recorder>) -> (tempfile::TempDir, Agent) {
        agent_with(model, harness, Settings::default())
    }

    fn agent_with(
        model: Arc<Scripted>,
        harness: Arc<Recorder>,
        settings: Settings,
    ) -> (tempfile::TempDir, Agent) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("repo")).unwrap();
        let ws = Workspace::new(&dir.path().join("repo"), false).unwrap();
        let a = Agent::new(
            model,
            harness,
            ws,
            settings,
            &dir.path().join("t"),
            Box::new(std::io::sink()),
        )
        .unwrap();
        (dir, a)
    }

    #[test]
    fn a_turn_runs_tools_returns_results_and_keeps_history_append_only() {
        let thinking = json!({"type": "thinking", "thinking": "", "signature": "sig-1"});
        let model = Scripted::new(vec![
            reply(
                "tool_use",
                json!([thinking, {"type": "tool_use", "id": "t1", "name": "bash",
                "input": {"command": "echo hi > out.txt", "timeout_secs": null}}]),
            ),
            reply(
                "end_turn",
                json!([{"type": "text", "text": "Wrote out.txt."}]),
            ),
        ]);
        let harness = Arc::new(Recorder::default());
        let (_d, mut a) = agent(model.clone(), harness.clone());
        let end = a.turn("make out.txt", Origin::Human).unwrap();
        assert_eq!(
            (end.text.as_str(), end.stop_reason.as_str()),
            ("Wrote out.txt.", "end_turn")
        );
        assert_eq!(
            std::fs::read_to_string(a.workspace.root.join("out.txt")).unwrap(),
            "hi\n"
        );
        assert_eq!(end.usage.input, 20);

        let seen = model.seen.lock().unwrap();
        assert!(seen[0]["system"][0]["text"]
            .as_str()
            .unwrap()
            .contains("predict: lines"));
        let second = seen[1]["messages"].as_array().unwrap();
        // prompt, header, reply, results, header
        assert_eq!(second.len(), 5);
        // The thinking block goes back exactly as it came.
        assert_eq!(second[2]["content"][0], thinking);
        let results = second[3]["content"].as_array().unwrap();
        assert_eq!(results[0]["tool_use_id"], "t1");
        assert_eq!(results[0]["is_error"], false);
        assert_eq!(results[1]["text"], "noesis memory: a note");

        let tools = harness.tools.lock().unwrap();
        assert_eq!(
            (
                tools[0].tool_name.as_str(),
                tools[0].tool_input["command"].as_str()
            ),
            ("Bash", Some("echo hi > out.txt"))
        );
        assert_eq!(tools[0].host.as_deref(), Some("noesis"));
        let stops = harness.stops.lock().unwrap();
        assert_eq!(stops[0].last_message.as_deref(), Some("Wrote out.txt."));
        assert!(!stops[0].stop_hook_active);
    }

    #[test]
    fn a_gate_block_continues_the_turn_once() {
        let model = Scripted::new(vec![
            reply("end_turn", json!([{"type": "text", "text": "Done."}])),
            reply("end_turn", json!([{"type": "text", "text": "Tests pass."}])),
        ]);
        let harness = Arc::new(Recorder {
            block_first: true,
            ..Recorder::default()
        });
        let (_d, mut a) = agent(model.clone(), harness.clone());
        let end = a.turn("fix it", Origin::Human).unwrap();
        assert_eq!((end.text.as_str(), end.gate_blocks), ("Tests pass.", 1));
        let stops = harness.stops.lock().unwrap();
        assert_eq!(stops.len(), 2);
        assert!(stops[1].stop_hook_active && stops[0].prompt_id == stops[1].prompt_id);
        let seen = model.seen.lock().unwrap();
        let feedback = &seen[1]["messages"][3]["content"][0]["text"];
        assert!(
            feedback.as_str().unwrap().contains("run the tests"),
            "{feedback}"
        );
    }

    #[test]
    fn cut_off_and_refused_calls_never_run_and_are_answered() {
        let model = Scripted::new(vec![
            reply(
                "max_tokens",
                json!([{"type": "tool_use", "id": "t1", "name": "bash",
                "input": {"command": "touch cut.txt", "timeout_secs": null}}]),
            ),
            reply(
                "refusal",
                json!([{"type": "tool_use", "id": "t2", "name": "bash",
                "input": {"command": "touch refused.txt", "timeout_secs": null}}]),
            ),
            reply("end_turn", json!([{"type": "text", "text": "ok"}])),
        ]);
        let harness = Arc::new(Recorder::default());
        let (_d, mut a) = agent(model.clone(), harness.clone());
        let end = a.turn("go", Origin::Human).unwrap();
        assert_eq!(end.stop_reason, "refusal");
        assert!(
            !a.workspace.root.join("cut.txt").exists()
                && !a.workspace.root.join("refused.txt").exists()
        );
        a.turn("next", Origin::Human).unwrap();
        let seen = model.seen.lock().unwrap();
        let cut = &seen[1]["messages"][3]["content"][0];
        assert_eq!(
            (cut["tool_use_id"].as_str(), cut["is_error"].as_bool()),
            (Some("t1"), Some(true))
        );
        // The refused turn's call is answered before the next prompt.
        let msgs = seen[2]["messages"].as_array().unwrap();
        let next = &msgs[msgs.len() - 2];
        assert_eq!(next["content"][0]["tool_use_id"], "t2");
        assert_eq!(next["content"][1]["text"], "next");
        assert!(harness.tools.lock().unwrap().is_empty());
    }

    #[test]
    fn every_request_ends_with_a_fresh_turn_scoped_header_and_history_stays_append_only() {
        let model = Scripted::new(vec![
            reply(
                "tool_use",
                json!([{"type": "tool_use", "id": "t1", "name": "write_file",
                "input": {"path": "src/lib.rs", "content": "pub fn f() {}\n"}}]),
            ),
            reply(
                "tool_use",
                json!([{"type": "tool_use", "id": "t2", "name": "bash",
                "input": {"command": "make test", "timeout_secs": null}}]),
            ),
            reply("end_turn", json!([{"type": "text", "text": "Done."}])),
            reply("end_turn", json!([{"type": "text", "text": "Second."}])),
        ]);
        let (_d, mut a) = agent(model.clone(), Arc::new(Recorder::default()));
        std::fs::create_dir_all(a.workspace.root.join("src")).unwrap();
        std::fs::write(
            a.workspace.root.join("Makefile"),
            "test:\n\t@test -f src/lib.rs\n",
        )
        .unwrap();
        a.turn("add f", Origin::Human).unwrap();
        a.turn("now g", Origin::Human).unwrap();
        let seen = model.seen.lock().unwrap();
        assert_eq!(seen.len(), 4);
        for (i, req) in seen.iter().enumerate() {
            let msgs = req["messages"].as_array().unwrap();
            let last = msgs.last().unwrap();
            assert_eq!(
                (last["role"].as_str(), last["clear_at"].as_str()),
                (Some("system"), Some("next_user_message")),
                "request {i}"
            );
            assert_eq!(msgs[msgs.len() - 2]["role"], "user", "request {i}");
            // Append-only: each request extends the one before it.
            if i > 0 {
                let prev = seen[i - 1]["messages"].as_array().unwrap();
                assert_eq!(&msgs[..prev.len()], &prev[..], "request {i}");
            }
        }
        let header = |i: usize| {
            seen[i]["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert!(header(0).contains("goal: add f") && header(0).contains("last check: none yet"));
        assert!(
            header(1).contains("edited this session (newest first): src/lib.rs"),
            "{}",
            header(1)
        );
        assert!(header(1).contains("evidence: code changed since the last passing check"));
        assert!(header(2).contains("passed, 1 request ago"), "{}", header(2));
        assert!(header(2).contains("evidence: the last code edit is covered by a passing check"));
        assert!(
            header(3).contains("goal: now g") && header(3).contains("session began with: add f")
        );
        assert!(
            header(3).contains("turn 2 · request 4 · context 10 tokens"),
            "{}",
            header(3)
        );
        // The transcript keeps each header as a system entry.
        let t = std::fs::read_to_string(a.transcript_path()).unwrap();
        assert_eq!(t.matches("\"subtype\":\"noesis_header\"").count(), 4);
    }

    #[test]
    fn without_turn_scoped_system_messages_the_header_ends_the_user_message() {
        let model = Scripted::new(vec![reply(
            "end_turn",
            json!([{"type": "text", "text": "ok"}]),
        )]);
        let sonnet = Settings {
            model: "claude-sonnet-5".into(),
            ..Settings::default()
        };
        let (_d, mut a) = agent_with(model.clone(), Arc::new(Recorder::default()), sonnet);
        a.turn("hello", Origin::Human).unwrap();
        let seen = model.seen.lock().unwrap();
        let msgs = seen[0]["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 1);
        let content = msgs[0]["content"].as_array().unwrap();
        assert_eq!(content[0]["text"], "hello");
        assert!(content[1]["text"]
            .as_str()
            .unwrap()
            .starts_with("noesis workspace header"));
    }

    #[test]
    fn a_failed_request_leaves_no_header_before_the_next_prompt_and_the_flag_turns_it_off() {
        // The script is empty: the first request fails.
        let model = Scripted::new(vec![]);
        let (_d, mut a) = agent(model.clone(), Arc::new(Recorder::default()));
        assert!(a.turn("first", Origin::Human).is_err());
        a.header = false;
        assert!(a.turn("second", Origin::Human).is_err());
        let seen = model.seen.lock().unwrap();
        let msgs = seen[1]["messages"].as_array().unwrap();
        assert!(msgs.iter().all(|m| m["role"] == "user"), "{msgs:?}");
        assert_eq!(msgs.len(), 2);
    }

    #[test]
    fn the_gate_folds_the_models_copy_of_a_reread_but_noesisd_sees_it_raw() {
        let read = |id: &str| {
            reply(
                "tool_use",
                json!([{"type": "tool_use", "id": id, "name": "read_file",
                "input": {"path": "big.rs", "offset": null, "limit": null, "full_output": null}}]),
            )
        };
        let model = Scripted::new(vec![
            read("t1"),
            read("t2"),
            reply("end_turn", json!([{"type": "text", "text": "Read it."}])),
            read("t3"),
            reply("end_turn", json!([{"type": "text", "text": "Again."}])),
        ]);
        let harness = Arc::new(Recorder::default());
        let (_d, mut a) = agent(model.clone(), harness.clone());
        std::fs::write(a.workspace.root.join("big.rs"), "fn f() {}\n".repeat(100)).unwrap();
        a.turn("read big.rs twice", Origin::Human).unwrap();
        a.gating = false;
        a.turn("and once more", Origin::Human).unwrap();
        let seen = model.seen.lock().unwrap();
        let result = |req: usize| {
            let msgs = seen[req]["messages"].as_array().unwrap();
            msgs[msgs.len() - 2]["content"][0]["content"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert!(
            result(1).contains("fn f() {}"),
            "the first read passes whole"
        );
        assert!(
            result(2).starts_with("[unchanged since you read this file (1 request ago)"),
            "{}",
            result(2)
        );
        // --no-gating: the third read passes whole.
        assert!(result(4).contains("fn f() {}"));
        let tools = harness.tools.lock().unwrap();
        assert!(
            tools[1].output_tail.contains("fn f() {}"),
            "noesisd gets the raw output"
        );
        assert_eq!(a.gate.stats.gated_calls, 1);
        let t = std::fs::read_to_string(a.transcript_path()).unwrap();
        assert!(
            t.contains("\"subtype\":\"noesis_gated\"") && t.contains("\"rule\":\"repeat-read\"")
        );
    }

    #[test]
    fn the_repos_agent_instructions_go_in_the_system_prompt() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(project_instructions(dir.path()), None);
        std::fs::write(dir.path().join("CLAUDE.md"), "@AGENTS.md\n").unwrap();
        std::fs::write(
            dir.path().join("AGENTS.md"),
            "Run `make test`.\n@docs/style.md\n@gone.md\n",
        )
        .unwrap();
        std::fs::create_dir(dir.path().join("docs")).unwrap();
        std::fs::write(dir.path().join("docs/style.md"), "No em dashes.").unwrap();
        let (name, text) = project_instructions(dir.path()).unwrap();
        assert_eq!(name, "AGENTS.md");
        assert!(
            text.contains("Run `make test`.") && text.contains("No em dashes."),
            "{text}"
        );
        assert!(text.contains("[gone.md could not be read"), "{text}");
        std::fs::remove_file(dir.path().join("AGENTS.md")).unwrap();
        std::fs::write(
            dir.path().join("AGENTS.md"),
            "x".repeat(MAX_INSTRUCTIONS_CHARS + 10),
        )
        .unwrap();
        let (_, text) = project_instructions(dir.path()).unwrap();
        assert!(
            text.ends_with("read AGENTS.md for the rest]"),
            "{}",
            &text[text.len() - 80..]
        );

        let model = Scripted::new(vec![reply(
            "end_turn",
            json!([{"type": "text", "text": "ok"}]),
        )]);
        let (_d, mut a) = agent(model.clone(), Arc::new(Recorder::default()));
        std::fs::write(a.workspace.root.join("AGENTS.md"), "Use uv.").unwrap();
        // Read at session start: a fresh agent in this workspace sees it.
        let ws = Workspace::new(&a.workspace.root, false).unwrap();
        let b = Agent::new(
            model.clone(),
            Arc::new(Recorder::default()),
            ws,
            Settings::default(),
            &_d.path().join("t2"),
            Box::new(std::io::sink()),
        )
        .unwrap();
        assert!(b
            .system
            .contains("The repository's instructions for agents (AGENTS.md):\n\nUse uv."));
        a.turn("hi", Origin::Human).unwrap();
    }

    /// A session resumed from its transcript sends, byte for byte, the
    /// request the original would have sent next: tool results, a refused
    /// call answered by a review's wake, and the headers all replay.
    fn resumed_request_matches(settings: Settings) {
        let model = Scripted::new(vec![
            reply(
                "tool_use",
                json!([{"type": "thinking", "thinking": "", "signature": "sig-1"},
                    {"type": "tool_use", "id": "t1", "name": "write_file",
                    "input": {"path": "src/lib.rs", "content": "pub fn f() {}\n"}}]),
            ),
            reply("end_turn", json!([{"type": "text", "text": "Done."}])),
            reply(
                "refusal",
                json!([{"type": "tool_use", "id": "t2", "name": "bash",
                "input": {"command": "touch x", "timeout_secs": null}}]),
            ),
            reply("end_turn", json!([{"type": "text", "text": "Reviewed."}])),
            reply("end_turn", json!([{"type": "text", "text": "Third."}])),
        ]);
        let (dir, mut a) = agent_with(model.clone(), Arc::new(Recorder::default()), settings);
        a.turn("add f", Origin::Human).unwrap();
        a.turn("now g", Origin::Human).unwrap();
        a.turn("a finding", Origin::Review).unwrap();

        let text = std::fs::read_to_string(a.transcript_path()).unwrap();
        let r = crate::resume::replay(&text).unwrap();
        assert_eq!((r.prompts, r.last_prompt.as_deref()), (2, Some("now g")));
        let resumed_model = Scripted::new(vec![reply(
            "end_turn",
            json!([{"type": "text", "text": "Third."}]),
        )]);
        let ws = Workspace::new(&a.workspace.root, false).unwrap();
        let mut b = Agent::resume(
            resumed_model.clone(),
            Arc::new(Recorder::default()),
            ws,
            r,
            &dir.path().join("t"),
            Box::new(std::io::sink()),
        )
        .unwrap();
        assert_eq!(b.session_id, a.session_id);
        assert_eq!(b.history, a.history);
        assert_eq!(b.ledger, a.ledger);
        assert_eq!(b.total, a.total);
        assert_eq!(b.system, a.system);

        b.turn("third", Origin::Human).unwrap();
        a.turn("third", Origin::Human).unwrap();
        let original = model.seen.lock().unwrap().last().unwrap().to_string();
        let resumed = resumed_model.seen.lock().unwrap()[0].to_string();
        assert_eq!(resumed, original);
        // The refused call was answered before the review's findings.
        assert!(original.contains(crate::history::NOT_RUN));
    }

    /// A session past its nap limit asks for a checkpoint on the history as
    /// it is (so the cache still matches), runs none of the calls in it,
    /// then goes on in a fresh conversation that starts from the checkpoint
    /// and the human's request; a resume replays the nap.
    #[test]
    fn past_the_limit_the_session_naps_into_a_fresh_conversation_from_its_checkpoint() {
        let mut big = reply(
            "tool_use",
            json!([{"type": "tool_use", "id": "t1", "name": "bash",
                "input": {"command": "echo one", "timeout_secs": null}}]),
        );
        big["usage"]["cache_read_input_tokens"] = json!(5000);
        let model = Scripted::new(vec![
            big,
            reply(
                "tool_use",
                json!([{"type": "text", "text": "CHECKPOINT: echo one ran; next say done"},
                    {"type": "tool_use", "id": "t2", "name": "bash",
                    "input": {"command": "touch never", "timeout_secs": null}}]),
            ),
            reply("end_turn", json!([{"type": "text", "text": "done"}])),
        ]);
        let (_d, mut a) = agent(model.clone(), Arc::new(Recorder::default()));
        a.nap_at = Some(1000);
        let end = a.turn("run echo, then say done", Origin::Human).unwrap();
        assert_eq!(
            (end.text.as_str(), end.stop_reason.as_str()),
            ("done", "end_turn")
        );
        assert!(!a.workspace.root.join("never").exists());

        let seen = model.seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        // The checkpoint request extends the first one's history unchanged.
        let first = seen[0]["messages"].as_array().unwrap();
        let checkpoint = seen[1]["messages"].as_array().unwrap();
        // (The first request's own header was turn-scoped and stays.)
        assert_eq!(checkpoint[..first.len()], first[..]);
        let ask = checkpoint.last().unwrap();
        assert_eq!(ask["role"], "system");
        let ask = ask["content"].as_str().unwrap();
        assert!(ask.starts_with("noesis workspace header"), "{ask}");
        assert!(
            ask.contains("noesis nap: this conversation has reached 5010 tokens"),
            "{ask}"
        );
        // The next request is a fresh conversation: the wake and a header.
        let fresh = seen[2]["messages"].as_array().unwrap();
        assert_eq!(fresh.len(), 2, "{fresh:?}");
        let wake = fresh[0]["content"][0]["text"].as_str().unwrap();
        assert!(
            wake.contains("CHECKPOINT: echo one ran; next say done"),
            "{wake}"
        );
        assert!(wake.contains("run echo, then say done"), "{wake}");
        assert!(fresh[1]["content"]
            .as_str()
            .unwrap()
            .contains("context 0 tokens"));
        assert_eq!(seen[2]["system"], seen[0]["system"]);
        drop(seen);

        let text = std::fs::read_to_string(a.transcript_path()).unwrap();
        let r = crate::resume::replay(&text).unwrap();
        assert_eq!(r.history, a.history);
        assert_eq!(r.ledger, a.ledger);
        assert_eq!(r.total, a.total);
    }

    #[test]
    fn without_a_limit_the_session_never_naps() {
        let mut big = reply("end_turn", json!([{"type": "text", "text": "one"}]));
        big["usage"]["input_tokens"] = json!(5000);
        let model = Scripted::new(vec![
            big,
            reply("end_turn", json!([{"type": "text", "text": "two"}])),
        ]);
        let (_d, mut a) = agent(model.clone(), Arc::new(Recorder::default()));
        a.nap_at = None;
        a.turn("one", Origin::Human).unwrap();
        assert_eq!(a.turn("two", Origin::Human).unwrap().text, "two");
        assert_eq!(model.seen.lock().unwrap().len(), 2);
    }

    /// A response that paused in the API's own tool loop (web search) is
    /// sent back as it is, with nothing after it, so the API resumes it; on
    /// a model whose header ends the user message too.
    fn a_paused_web_search_resumes(settings: Settings) {
        let model = Scripted::new(vec![
            reply(
                "pause_turn",
                json!([{"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search",
                    "input": {"query": "ureq 3 timeouts"}}]),
            ),
            reply("end_turn", json!([{"type": "text", "text": "Found it."}])),
        ]);
        let (_d, mut a) = agent_with(model.clone(), Arc::new(Recorder::default()), settings);
        let end = a.turn("look up ureq timeouts", Origin::Human).unwrap();
        assert_eq!(
            (end.text.as_str(), end.stop_reason.as_str()),
            ("Found it.", "end_turn")
        );
        let seen = model.seen.lock().unwrap();
        let names: Vec<&str> = seen[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(&names[names.len() - 2..], ["web_search", "web_fetch"]);
        let (first, second) = (
            seen[0]["messages"].as_array().unwrap(),
            seen[1]["messages"].as_array().unwrap(),
        );
        assert_eq!(second[..first.len()], first[..]);
        assert_eq!(second.len(), first.len() + 1);
        assert_eq!(
            second.last().unwrap()["content"][0]["type"],
            "server_tool_use"
        );
        drop(seen);
        let text = std::fs::read_to_string(a.transcript_path()).unwrap();
        assert_eq!(crate::resume::replay(&text).unwrap().history, a.history);
    }

    #[test]
    fn a_paused_web_search_is_sent_back_as_it_is() {
        a_paused_web_search_resumes(Settings::default());
        a_paused_web_search_resumes(Settings {
            model: "claude-sonnet-5".into(),
            ..Settings::default()
        });
    }

    #[test]
    fn without_web_the_request_has_only_the_local_tools() {
        let model = Scripted::new(vec![reply(
            "end_turn",
            json!([{"type": "text", "text": "ok"}]),
        )]);
        let (_d, mut a) = agent_with(
            model.clone(),
            Arc::new(Recorder::default()),
            Settings {
                web: false,
                ..Settings::default()
            },
        );
        a.turn("hi", Origin::Human).unwrap();
        let tools = model.seen.lock().unwrap()[0]["tools"].clone();
        assert!(
            tools
                .as_array()
                .unwrap()
                .iter()
                .all(|t| t["type"].is_null()),
            "{tools}"
        );
    }

    #[test]
    fn a_resumed_session_sends_what_the_original_would_have() {
        resumed_request_matches(Settings::default());
    }

    #[test]
    fn a_resumed_session_matches_without_turn_scoped_headers() {
        resumed_request_matches(Settings {
            model: "claude-sonnet-5".into(),
            ..Settings::default()
        });
    }

    #[test]
    fn a_session_resumes_only_in_its_own_workspace() {
        let model = Scripted::new(vec![reply(
            "end_turn",
            json!([{"type": "text", "text": "ok"}]),
        )]);
        let (dir, mut a) = agent(model.clone(), Arc::new(Recorder::default()));
        a.turn("hi", Origin::Human).unwrap();
        let r =
            crate::resume::replay(&std::fs::read_to_string(a.transcript_path()).unwrap()).unwrap();
        std::fs::create_dir_all(dir.path().join("other")).unwrap();
        let ws = Workspace::new(&dir.path().join("other"), false).unwrap();
        let e = Agent::resume(
            model,
            Arc::new(Recorder::default()),
            ws,
            r,
            &dir.path().join("t"),
            Box::new(std::io::sink()),
        )
        .err()
        .unwrap()
        .to_string();
        assert!(e.contains("resume it from there"), "{e}");
    }

    /// A model that never answers until it is stopped, as when the API is
    /// silent while it thinks.
    struct Silent {
        seen: Mutex<Vec<Value>>,
    }

    impl Model for Silent {
        fn send(&self, body: &Value, stop: &AtomicBool, _: &mut dyn FnMut(Shown)) -> Result<Value> {
            self.seen.lock().unwrap().push(body.clone());
            while !stop.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(10));
            }
            Err(crate::interrupt::Interrupted.into())
        }
    }

    fn interrupt_after(a: &Agent, ms: u64) {
        let i = a.workspace.interrupt.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(ms));
            i.raise();
        });
    }

    #[test]
    fn an_interrupt_ends_a_silent_request_at_once_and_tells_the_model() {
        let model = Arc::new(Silent {
            seen: Mutex::new(Vec::new()),
        });
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::new(dir.path(), false).unwrap();
        let mut a = Agent::new(
            model.clone(),
            Arc::new(Recorder::default()),
            ws,
            Settings::default(),
            &dir.path().join("t"),
            Box::new(std::io::sink()),
        )
        .unwrap();
        interrupt_after(&a, 100);
        let started = std::time::Instant::now();
        let end = a.turn("think hard", Origin::Human).unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(end.stop_reason, "interrupted");
        assert!(!a.workspace.interrupt.raised(), "cleared once handled");
        // The header no response followed is gone; the note follows the prompt.
        let roles: Vec<&str> = a
            .history
            .messages()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["user", "user"]);
        assert_eq!(a.history.messages()[1]["content"][0]["text"], INTERRUPTED);
        // And the session resumes to the same history.
        let r =
            crate::resume::replay(&std::fs::read_to_string(a.transcript_path()).unwrap()).unwrap();
        assert_eq!(r.history, a.history);
    }

    #[test]
    fn an_interrupt_kills_the_running_command_and_skips_the_calls_after_it() {
        let model = Scripted::new(vec![reply(
            "tool_use",
            json!([{"type": "tool_use", "id": "t1", "name": "bash",
                "input": {"command": "sleep 30", "timeout_secs": null}},
                {"type": "tool_use", "id": "t2", "name": "bash",
                "input": {"command": "touch after.txt", "timeout_secs": null}}]),
        )]);
        let (_d, mut a) = agent(model, Arc::new(Recorder::default()));
        interrupt_after(&a, 300);
        let started = std::time::Instant::now();
        let end = a.turn("wait", Origin::Human).unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(end.stop_reason, "interrupted");
        assert!(!a.workspace.root.join("after.txt").exists());
        let last = a.history.messages().last().unwrap()["content"].clone();
        assert_eq!(last[0]["tool_use_id"], "t1");
        assert!(
            last[0]["content"]
                .as_str()
                .unwrap()
                .contains("the human interrupted"),
            "{last}"
        );
        // t2 never ran; its result says so, then the note.
        let t2 = last
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["tool_use_id"] == "t2")
            .unwrap();
        assert_eq!(t2["content"], "not run: the human interrupted the turn");
        assert_eq!(
            last.as_array().unwrap().last().unwrap()["text"],
            INTERRUPTED
        );
    }
}
