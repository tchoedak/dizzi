//! AgentLoop (Phase 2 tracer bullet, D3): one session with the model. Each
//! human prompt runs a turn: request, run the tools the model asks for,
//! answer with their results, until it ends its turn and dizzid's gate
//! lets it stop. History is append-only.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use anyhow::Result;
use dizzi_contracts::{ReviewRequested, SessionStarted, StopRequested, ToolEnded};
use serde_json::{json, Value};

use crate::api::{parse_model, spend, Model, Provider, Request, Settings, Spent, Usage};
use crate::failover::{self, Billing, Candidate, Exhausted, Now, Review};
use crate::gating::OutputGate;
use crate::harness::Harness;
use crate::header::{self, Body, Ledger};
use crate::history::History;
use crate::instructions::{self, Loaded};
use crate::nap;
use crate::resume::Resumed;
use crate::sse::Shown;
use crate::tools::{check_processes, definitions, git_definition, Workspace};
use crate::transcript::Transcript;
use crate::view::{self, Event, View};

/// Model requests in one turn before the loop stops it.
pub const MAX_STEPS: usize = 200;
/// What the model is told after the human interrupts a turn.
pub const INTERRUPTED: &str = "[The human interrupted this turn. Whatever you were writing or running was stopped; anything not shown above never happened. Wait for their next message.]";

pub const BASE_SYSTEM: &str = "You are dizzi, a coding agent working in a repository on the user's machine. You act on the workspace through four tools: read_file, write_file, edit_file and bash (sandboxed: it can write only inside the workspace and temporary directories). When web_search and web_fetch are offered, use them for what the workspace cannot tell you: current documentation, release notes, error messages from outside the code.

Work like a careful senior engineer:
- Read the relevant code before changing it, and keep changes to what the task needs.
- After changing code, run the checks that prove the change (tests, build, type check) and report what they showed.
- If you could not verify something, say so plainly; never claim success you did not observe.
- If the request is ambiguous in a way that changes the work, ask before starting.
- End your turn with a short report: what you changed, what you ran and its result, and anything left open.
- While iterating on a headline number across turns (a benchmark pass rate), write `metric: <name> <value>` on its own line so the header keeps the latest; never for a one-off answer. `metric: <name> -` clears it.";

/// Where a turn's input came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    Human,
    /// A review's findings: a continuation, as Claude Code's wake is.
    Review,
}

/// Builds the API for a provider; an error when it has no key.
pub type BuildModel = Box<dyn Fn(&Provider) -> Result<Arc<dyn Model>> + Send>;
/// How a provider's model is paid for.
pub type BillingOf = Box<dyn Fn(&Provider, &str) -> Billing + Send>;

/// What a session fails over with when its usage runs out
/// (docs/failover.md). The session's `failover` is `None` with
/// `--no-failover`, the ablation.
pub struct Failover {
    /// The chain, read when usage runs out, so an edit by `/failover`
    /// applies at once.
    pub chain: Box<dyn Fn() -> Result<Vec<failover::Entry>> + Send>,
    /// The API for a provider; an error when it has no key.
    pub build: BuildModel,
    pub billing: BillingOf,
    /// The reviewer's family, asked when usage runs out.
    pub review: Box<dyn Fn() -> Review + Send>,
    /// Models that ran out this session, as sessions label them.
    pub tried: Vec<String>,
}

/// What a turn stopped with when usage ran out and no fallback is set.
pub const NO_FALLBACKS: &str = "no fallback models are set (`/failover add provider:model` in a session, or ~/.dizzi/failover.toml); /model or --model switches now";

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
    /// `total` by model, for pricing a session that switched.
    pub spent: Vec<Spent>,
    view: Box<dyn View>,
    /// What the workspace header is rendered from.
    ledger: Ledger,
    /// Send the workspace header before each request (1.1). The ablation
    /// flag: `dizzi run --no-header`.
    pub header: bool,
    /// What of each tool output enters the conversation (8.2, 8.3).
    pub gate: OutputGate,
    /// The ablation flag: `dizzi run --no-gating`.
    pub gating: bool,
    /// Context, in tokens, at which the session naps (13.3); `None` never
    /// does (`dizzi run --no-nap`).
    pub nap_at: Option<u64>,
    /// The instruction files in the system prompt, the human's first. Empty
    /// for a resumed session, whose recorded prompt is reused.
    pub instructions: Vec<Loaded>,
    /// Cached request tools, rebuilt between turns by /mcp.
    tools: Value,
    /// `None`: usage running out stops the turn (`--no-failover`).
    pub failover: Option<Failover>,
}

/// A new session's own parts (`Agent::start`).
struct Started {
    session_id: String,
    transcript: Transcript,
    system: String,
    instructions: Vec<Loaded>,
}

/// The tool list a session sends: dizzi's own, then the MCP tools. A
/// read-only session gets neither the write tools nor MCP's, which run
/// outside the sandbox.
fn tool_list(workspace: &Workspace) -> Value {
    let mut t = definitions();
    if let Some(a) = t.as_array_mut() {
        if workspace.read_only && !workspace.sandbox {
            // No shell without the sandbox: git reads instead.
            a.retain(|d| d["name"] == "read_file");
            a.push(git_definition());
        } else if workspace.read_only {
            a.retain(|d| !matches!(d["name"].as_str(), Some("write_file" | "edit_file")));
            for d in a.iter_mut().filter(|d| d["name"] == "bash") {
                d["description"] = json!(READ_ONLY_BASH);
            }
        } else {
            a.extend(workspace.mcp.definitions());
        }
    }
    t
}

/// What a step line shows of a call: bash's command, git's arguments, an
/// MCP call's input, else the path.
fn step_label(name: &str, input: &Value, mcp: bool) -> String {
    match name {
        "bash" => input["command"].as_str().unwrap_or_default().to_string(),
        "git" => input["args"].as_array().map_or(String::new(), |a| {
            a.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ")
        }),
        _ if mcp => input.to_string().chars().take(120).collect(),
        _ => input["path"].as_str().unwrap_or_default().to_string(),
    }
}

/// bash's description in a read-only session.
const READ_ONLY_BASH: &str = "Run a shell command in the workspace root with /bin/sh. This session is read-only: it can read anything but write only temporary directories. Returns the exit code and the end of stdout and stderr combined. Use it for git, grep, listing files and read-only checks.";

/// A session resumes only in the workspace it ran in.
fn ran_here(r: &Resumed, workspace: &Workspace) -> Result<()> {
    if std::path::Path::new(&r.cwd) != workspace.root {
        anyhow::bail!(
            "session {} ran in {}; resume it from there",
            r.session_id,
            r.cwd
        );
    }
    Ok(())
}

impl Agent {
    pub fn new(
        model: Arc<dyn Model>,
        harness: Arc<dyn Harness>,
        workspace: Workspace,
        settings: Settings,
        user: Option<Loaded>,
        transcript_dir: &std::path::Path,
        view: Box<dyn View>,
    ) -> Result<Self> {
        let s = Self::start(&*harness, &workspace, &settings, user, transcript_dir)?;
        let history = History::new(settings.caps().turn_scoped_system);
        Ok(Self {
            model,
            harness,
            settings,
            session_id: s.session_id,
            transcript: s.transcript,
            system: s.system,
            history,
            total: Usage::default(),
            spent: Vec::new(),
            view,
            ledger: Ledger::default(),
            header: true,
            gate: OutputGate::default(),
            gating: true,
            nap_at: Some(nap::DEFAULT_NAP_AT),
            instructions: s.instructions,
            tools: tool_list(&workspace),
            workspace,
            failover: None,
        })
    }

    /// Starts a brand new session in place (`/clear` in the REPL): a new
    /// id, transcript, system prompt (the instruction files read again) and
    /// dizzid session, with an empty history, ledger, output gate and cost.
    /// The model, settings, flags and workspace carry over, its MCP
    /// connections and interrupt included. Everything new is made before
    /// anything is replaced, so an error leaves the session as it was.
    pub fn restart(&mut self, user: Option<Loaded>) -> Result<()> {
        let dir = self
            .transcript
            .path()
            .parent()
            .ok_or_else(|| anyhow::anyhow!("the transcript has no directory"))?
            .to_path_buf();
        let s = Self::start(&*self.harness, &self.workspace, &self.settings, user, &dir)?;
        self.session_id = s.session_id;
        self.transcript = s.transcript;
        self.system = s.system;
        self.instructions = s.instructions;
        self.history = History::new(self.settings.caps().turn_scoped_system);
        self.total = Usage::default();
        self.spent.clear();
        self.ledger = Ledger::default();
        self.gate = OutputGate::default();
        Ok(())
    }

    /// What a new session starts with: its id and transcript, dizzid told
    /// it started, and the system prompt built and recorded.
    fn start(
        harness: &dyn Harness,
        workspace: &Workspace,
        settings: &Settings,
        user: Option<Loaded>,
        transcript_dir: &std::path::Path,
    ) -> Result<Started> {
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
        if let Some(n) = workspace.mcp.prompt_note() {
            system.push(' ');
            system.push_str(&n);
        }
        let home = dizzi_contracts::paths::user_home().unwrap_or_default();
        let repo = instructions::repo(&workspace.root, &home);
        if let Some(u) = &user {
            system.push_str(&format!(
                "\n\nThe human's own instructions for agents, in every repository ({}):\n\n{}",
                u.name, u.text
            ));
        }
        if let Some(r) = &repo {
            system.push_str(&format!(
                "\n\nThe repository's instructions for agents ({}):\n\n{}",
                r.name, r.text
            ));
        }
        let instructions = user.into_iter().chain(repo).collect();
        if let Some(c) = context {
            system.push_str("\n\n");
            system.push_str(&c);
        }
        transcript.session(&system, settings, &workspace.root, &workspace.mcp.tools)?;
        Ok(Started {
            session_id,
            transcript,
            system,
            instructions,
        })
    }

    /// Continues a session from its transcript (`dizzi run --resume`):
    /// the same id, system prompt and history, appending to the same file.
    /// dizzid is not told the session started again, since its context is
    /// already in the recorded system prompt. The output gate starts empty,
    /// so a file read before the resume is shown whole once more.
    pub fn resume(
        model: Arc<dyn Model>,
        harness: Arc<dyn Harness>,
        workspace: Workspace,
        r: Resumed,
        transcript_dir: &std::path::Path,
        view: Box<dyn View>,
    ) -> Result<Self> {
        ran_here(&r, &workspace)?;
        let transcript = Transcript::create(transcript_dir, &r.session_id)?;
        Ok(Self {
            model,
            harness,
            settings: r.settings,
            session_id: r.session_id,
            transcript,
            system: r.system,
            history: r.history,
            total: r.total,
            spent: r.spent,
            view,
            ledger: r.ledger,
            header: true,
            gate: OutputGate::default(),
            gating: true,
            nap_at: Some(nap::DEFAULT_NAP_AT),
            instructions: Vec::new(),
            tools: tool_list(&workspace),
            workspace,
            failover: None,
        })
    }

    /// Between turns only. Record a changed tool surface before swapping the
    /// dispatcher and cached request definitions. Reconnects may only change clients.
    pub fn replace_mcp(&mut self, mcp: crate::mcp::Mcp) -> Result<()> {
        if self.workspace.read_only {
            anyhow::bail!("MCP is off in read-only sessions");
        }
        if self.workspace.mcp.tools != mcp.tools {
            let mut system = self.system.clone();
            if let Some(note) = self.workspace.mcp.prompt_note() {
                system = system.replacen(&format!(" {note}"), "", 1);
            }
            if let Some(note) = mcp.prompt_note() {
                let root = format!(
                    "\n\nThe workspace root is {}.",
                    self.workspace.root.display()
                );
                let end = system.find(&root).map_or(system.len(), |i| i + root.len());
                system.insert_str(end, &format!(" {note}"));
            }
            self.transcript.mcp(&system, &mcp.tools)?;
            self.system = system;
        }
        self.workspace.mcp = mcp;
        self.tools = tool_list(&self.workspace);
        Ok(())
    }

    /// Takes up another session in place (`/resume` in the REPL): its id,
    /// transcript, system prompt, history, ledger, cost and settings, on
    /// `model`, as `resume` rebuilds them. The flags, workspace, MCP
    /// connections and interrupt carry over, so the session must have run
    /// here with the same MCP tools. The output gate starts empty. A refusal
    /// leaves the current session as it was.
    pub fn reopen(&mut self, model: Arc<dyn Model>, r: Resumed) -> Result<()> {
        if r.session_id == self.session_id {
            anyhow::bail!("already in session {}", r.session_id);
        }
        ran_here(&r, &self.workspace)?;
        if r.mcp != self.workspace.mcp.tools {
            anyhow::bail!(
                "session {} ran with other MCP tools than this one, use /mcp to match them or resume it with dizzi run --resume {}",
                r.session_id,
                r.session_id
            );
        }
        let dir = self
            .transcript
            .path()
            .parent()
            .ok_or_else(|| anyhow::anyhow!("the transcript has no directory"))?
            .to_path_buf();
        let transcript = Transcript::create(&dir, &r.session_id)?;
        self.model = model;
        self.settings = r.settings;
        self.session_id = r.session_id;
        self.transcript = transcript;
        self.system = r.system;
        self.history = r.history;
        self.total = r.total;
        self.spent = r.spent;
        self.ledger = r.ledger;
        self.instructions = Vec::new();
        self.gate = OutputGate::default();
        Ok(())
    }

    fn add_usage(&mut self, u: Usage) {
        self.total.add(u);
        spend(&mut self.spent, &self.settings, u);
    }

    /// Goes on with `model` and `settings` from the next request, between
    /// turns. The history is kept as it is; each provider sends what of it
    /// the new model can take (`history::portable`), so a switch back sends
    /// the original again. Recorded, so a resume switches at the same point.
    pub fn switch(&mut self, model: Arc<dyn Model>, settings: Settings) -> Result<()> {
        self.switch_for(model, settings, None)
    }

    /// `switch`, recording why when dizzi made it rather than the human.
    fn switch_for(
        &mut self,
        model: Arc<dyn Model>,
        settings: Settings,
        reason: Option<&str>,
    ) -> Result<()> {
        if settings.web != self.settings.web {
            anyhow::bail!(
                "the web tools are fixed for a session: changing them would drop its thinking"
            );
        }
        self.transcript.settings(&settings, reason)?;
        self.history
            .set_turn_scoped(settings.caps().turn_scoped_system);
        self.model = model;
        self.settings = settings;
        Ok(())
    }

    pub fn transcript_path(&self) -> std::path::PathBuf {
        self.transcript.path().to_path_buf()
    }

    /// A line from dizzi itself.
    fn say(&mut self, s: &str) {
        self.view.show(Event::Note(s.to_string()));
    }

    /// What the loop has seen this session (the header's source).
    pub fn ledger(&self) -> &Ledger {
        &self.ledger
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
        self.refresh_background();
        if let Some(r) = &self.workspace.registry {
            if let Err(e) = r.describe(
                &self.session_id,
                &self.settings.model,
                self.ledger.goal.as_deref(),
            ) {
                self.say(&format!("dizzi: could not update the /ps record: {e:#}"));
            }
        }
        let body = Body::gather(&self.workspace.root, self.workspace.sandbox);
        self.ledger.observe_git(&body.git);
        self.workspace.changed_sources(
            body.git
                .as_ref()
                .map_or(&[], |git| git.changed_sources.as_slice()),
        );
        let text = header::render(&self.ledger, &body);
        self.history.header(&text)?;
        self.transcript.header(prompt_id, &text, &self.ledger)?;
        self.ledger.background_rendered();
        Ok(())
    }

    fn refresh_background(&mut self) {
        let pids: Vec<u32> = self
            .ledger
            .background
            .iter()
            .filter(|job| job.alive)
            .map(|job| job.pid)
            .collect();
        if pids.is_empty() {
            self.ledger.refresh_background(Ok(Vec::new()));
            return;
        }
        self.ledger.refresh_background(check_processes(&pids));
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
        self.gate.begin_turn();
        match origin {
            Origin::Human => self.push_human(&prompt_id, input)?,
            Origin::Review => {
                self.push_meta(&prompt_id, vec![json!({"type": "text", "text": input})])?
            }
        }
        let mut usage = Usage::default();
        let mut gate_blocks = 0;
        let tools = self.tools.clone();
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
            let Some(resp) = self.request(&tools)? else {
                return self.interrupted(&prompt_id, vec![], usage, gate_blocks);
            };
            let u = Usage::of(&resp);
            self.ledger.context(Usage::context_of(&resp));
            usage.add(u);
            self.add_usage(u);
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
                    self.say("dizzi: the model declined this request (refusal); its tool calls were not run.");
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
                            self.say(&format!("dizzi gate: {r}"));
                            stop_hook_active = true;
                            self.push_meta(
                                &prompt_id,
                                vec![json!({"type": "text", "text": format!("Stop hook feedback (dizzi evidence gate): {r}")})],
                            )?;
                        }
                        _ => {
                            self.ledger.record_metrics(&text);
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
            "dizzi: stopped the turn after {MAX_STEPS} model requests"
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
            "dizzi: the context reached {context} tokens; napping (a checkpoint, then a fresh conversation)"
        ));
        self.ledger.request();
        let mut text = nap::checkpoint_request(context);
        if self.header {
            self.refresh_background();
            let body = Body::gather(&self.workspace.root, self.workspace.sandbox);
            self.ledger.observe_git(&body.git);
            self.workspace.changed_sources(
                body.git
                    .as_ref()
                    .map_or(&[], |git| git.changed_sources.as_slice()),
            );
            text = format!("{}\n\n{text}", header::render(&self.ledger, &body));
        }
        self.history.header(&text)?;
        self.transcript.header(prompt_id, &text, &self.ledger)?;
        self.ledger.background_rendered();
        if self.workspace.interrupt.raised() {
            return Ok(false);
        }
        let Some(resp) = self.request(tools)? else {
            return Ok(false);
        };
        let u = Usage::of(&resp);
        usage.add(u);
        self.add_usage(u);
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
                "dizzi: the model wrote no checkpoint (stop reason {}); napping without one",
                resp["stop_reason"]
            ));
        }
        self.history = History::new(self.settings.caps().turn_scoped_system);
        self.gate = OutputGate::default();
        self.transcript.nap(prompt_id, context)?;
        self.ledger.context(0);
        let wake = nap::wake(&self.ledger, context, &checkpoint);
        self.push_meta(prompt_id, vec![json!({"type": "text", "text": wake})])?;
        self.say("dizzi: napped; continuing from the checkpoint");
        Ok(true)
    }

    /// One model request; when the model's usage is spent, the same
    /// request on the first fallback that passes (docs/failover.md), and on
    /// the next if that one is spent too. Without one, the turn stops with
    /// what ran out and why no fallback was taken.
    fn request(&mut self, tools: &Value) -> Result<Option<Value>> {
        loop {
            match self.ask(tools) {
                Err(e) if e.is::<Exhausted>() => match self.fail_over() {
                    Ok(said) => said.iter().for_each(|l| self.say(l)),
                    Err(why) => return Err(e.context(why)),
                },
                r => return r,
            }
        }
    }

    /// Switches to the first fallback that passes every check, recorded with
    /// its reason. Returns the lines to tell the human, or why none was
    /// taken.
    fn fail_over(&mut self) -> std::result::Result<Vec<String>, String> {
        let Some(mut f) = self.failover.take() else {
            return Err("failover is off for this session (--no-failover)".into());
        };
        let r = self.fail_over_with(&mut f);
        self.failover = Some(f);
        r
    }

    fn fail_over_with(&mut self, f: &mut Failover) -> std::result::Result<Vec<String>, String> {
        let chain = (f.chain)().map_err(|e| format!("no failover: {e:#}"))?;
        if chain.is_empty() {
            return Err(NO_FALLBACKS.into());
        }
        let old = self.settings.model_label();
        if !f.tried.contains(&old) {
            f.tried.push(old.clone());
        }
        let mut models = Vec::new();
        let mut candidates = Vec::new();
        for entry in chain {
            let (provider, name) = parse_model(&entry.model).map_err(|e| format!("{e:#}"))?;
            let settings = Settings {
                provider,
                model: name,
                ..self.settings.clone()
            };
            let (model, ready) = match (f.build)(&settings.provider) {
                Ok(m) => {
                    let ready = m
                        .effort(settings.effort)
                        .map(|_| ())
                        .map_err(|e| format!("{e:#}"));
                    (Some(m), ready)
                }
                Err(e) => (None, Err(format!("cannot be sent to: {e:#}"))),
            };
            models.push(model);
            candidates.push(Candidate {
                billing: (f.billing)(&settings.provider, &settings.model),
                entry,
                settings,
                ready,
            });
        }
        let review = (f.review)();
        let now = Now {
            current: &self.settings,
            billing: (f.billing)(&self.settings.provider, &self.settings.model),
            context: self.ledger.context_tokens,
            tried: &f.tried,
            review: &review,
        };
        let (picked, skipped) = failover::pick(&candidates, &now);
        let Some(i) = picked else {
            return Err(format!(
                "no fallback could be taken: {}",
                skipped.join("; ")
            ));
        };
        let Some(model) = models[i].take() else {
            return Err(format!(
                "{} was picked but never built",
                candidates[i].entry.model
            ));
        };
        let settings = candidates[i].settings.clone();
        let new = settings.model_label();
        let reason = format!("failover: {old} ran out of usage");
        self.switch_for(model, settings, Some(&reason))
            .map_err(|e| format!("could not switch to {new}: {e:#}"))?;
        let mut said = vec![format!(
            "dizzi failover: {old} ran out of usage; now on {new} (/model switches back)"
        )];
        if !skipped.is_empty() {
            said.push(format!("dizzi failover: skipped {}", skipped.join("; ")));
        }
        Ok(said)
    }

    /// One model request, shown as it streams. It runs on its own thread so
    /// an interrupt returns at once (`None`) even while the API is silent;
    /// the request then stops at its next event and closes the connection.
    fn ask(&mut self, tools: &Value) -> Result<Option<Value>> {
        enum Msg {
            Shown(Shown),
            Done(Result<Value>),
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let model = self.model.clone();
        let worker_stop = stop.clone();
        // The worker owns copies, since an interrupt returns before it ends.
        let (settings, system, tools) = (self.settings.clone(), self.system.clone(), tools.clone());
        let messages = self.history.messages().to_vec();
        thread::spawn(move || {
            let shown = tx.clone();
            let req = Request {
                settings: &settings,
                system: &system,
                tools: &tools,
                messages: &messages,
            };
            let r = model.send(&req, &worker_stop, &mut |s| {
                let _ = shown.send(Msg::Shown(s));
            });
            let _ = tx.send(Msg::Done(r));
        });
        let end = loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(Msg::Shown(s)) => self.view.show(match s {
                    Shown::Text(t) => Event::Text(t),
                    Shown::ServerCall(name, what) => Event::ServerCall { name, what },
                    Shown::Thinking => Event::Thinking,
                    Shown::Tool(name) => Event::Calling(name),
                    Shown::Retry(why) => Event::Retry(why),
                }),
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
        self.view.show(Event::ResponseEnd);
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
        self.say("dizzi: interrupted");
        Ok(TurnEnd {
            text: String::new(),
            prompt_id: prompt_id.to_string(),
            stop_reason: "interrupted".into(),
            usage,
            gate_blocks,
        })
    }

    /// Runs one call; returns its result block and any context dizzid adds.
    fn run_tool(&mut self, prompt_id: &str, call: &Value) -> (Value, Option<String>) {
        let id = call["id"].as_str().unwrap_or_default().to_string();
        let name = call["name"].as_str().unwrap_or_default();
        let input = &call["input"];
        let mcp = self.workspace.mcp.owns(name);
        let label = step_label(name, input, mcp);
        // Shown before it runs, so the human sees what an interrupt would stop.
        self.view.show(Event::ToolStart {
            name: name.to_string(),
            label,
        });
        let started = std::time::Instant::now();
        let o = self.workspace.run(name, input);
        if !o.background.is_empty() {
            self.ledger.background_started(&o.background);
            for process in &o.background {
                if let Err(e) = self.transcript.background(prompt_id, process) {
                    self.say(&format!(
                        "dizzi: could not record a background process: {e:#}"
                    ));
                }
            }
        }
        self.view.show(Event::ToolEnd {
            ok: !o.is_error,
            summary: view::summary(name, input, &o),
            error: view::first_error(&o),
        });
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
            host: Some("dizzi".into()),
        });
        // The gate changes only the model's copy: dizzid and the header
        // saw the raw output above.
        let mut content = if self.gating {
            let file = o.host_input["file_path"].as_str();
            let result = if o.exit_code.is_some_and(|code| code != 0) {
                crate::gating::CommandResult::Exit(o.exit_code.unwrap())
            } else if o.timed_out {
                crate::gating::CommandResult::TimedOut(
                    input["timeout_secs"]
                        .as_u64()
                        .unwrap_or(crate::tools::DEFAULT_BASH_SECS)
                        .clamp(1, crate::tools::MAX_BASH_SECS),
                )
            } else if o.interrupted {
                crate::gating::CommandResult::Interrupted
            } else if o.exit_code == Some(0) {
                crate::gating::CommandResult::Success
            } else {
                crate::gating::CommandResult::Other
            };
            let a = self.gate.admit_command(
                self.ledger.step,
                name,
                input,
                file,
                &o.content,
                crate::gating::CommandOutcome {
                    is_error: o.is_error,
                    result,
                },
            );
            if let Some(rule) = a.rule {
                if let Err(e) = self.transcript.gated(
                    prompt_id,
                    &id,
                    rule.as_str(),
                    o.content.chars().count(),
                    a.content.chars().count(),
                ) {
                    self.say(&format!("dizzi: could not record a gated output: {e:#}"));
                }
            }
            a.content
        } else {
            o.content.clone()
        };
        if name == "bash" {
            if let Some(command) = input["command"].as_str() {
                if let Some(note) = self.workspace.stale_build_note(command) {
                    if !content.is_empty() && !content.ends_with('\n') {
                        content.push('\n');
                    }
                    content.push_str(&note);
                }
            }
        }
        (
            json!({"type": "tool_result", "tool_use_id": id, "content": content, "is_error": o.is_error}),
            note,
        )
    }

    /// The review request for a finished turn. Its last stop's
    /// `stop_hook_active`, as Claude Code sends it: set for a woken turn or
    /// one the gate blocked, so dizzid can link a woken turn as a fix.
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

    pub fn model(&self) -> Arc<dyn Model> {
        self.model.clone()
    }

    pub fn harness(&self) -> Arc<dyn Harness> {
        self.harness.clone()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use dizzi_contracts::SessionStarted;

    /// Answers requests from a script and keeps every request body, as the
    /// Anthropic provider would send it.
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
            req: &Request,
            _stop: &AtomicBool,
            on: &mut dyn FnMut(Shown),
        ) -> Result<Value> {
            self.seen.lock().unwrap().push(crate::anthropic::body(req));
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
            Some("dizzi: write predict: lines".into())
        }
        fn tool_ended(&self, t: &ToolEnded) -> Option<String> {
            self.tools.lock().unwrap().push(t.clone());
            Some("dizzi memory: a note".into())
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

    /// A model whose usage is spent: every request is an `Exhausted` error.
    #[derive(Default)]
    struct RunsOut {
        sent: Mutex<usize>,
    }

    impl Model for RunsOut {
        fn send(&self, _: &Request, _: &AtomicBool, _: &mut dyn FnMut(Shown)) -> Result<Value> {
            *self.sent.lock().unwrap() += 1;
            Err(Exhausted {
                what: "the Messages API".into(),
                why: "credit balance is too low".into(),
            }
            .into())
        }
    }

    /// Failover over `chain` (as `/failover add` takes each), where OpenAI
    /// is served by `openai` and Ollama by `ollama`; Ollama is free.
    fn failover_over(
        chain: &[&str],
        openai: Arc<dyn Model>,
        ollama: Arc<dyn Model>,
        review: Review,
    ) -> Failover {
        let chain: Vec<failover::Entry> = chain
            .iter()
            .map(|c| failover::Entry::parse_args(c).unwrap())
            .collect();
        Failover {
            chain: Box::new(move || Ok(chain.clone())),
            build: Box::new(move |p| match p {
                Provider::OpenAI => Ok(openai.clone()),
                Provider::Chat(n) if n == "ollama" => Ok(ollama.clone()),
                p => anyhow::bail!("no key for {}", p.name()),
            }),
            billing: Box::new(|p, _| match p {
                Provider::Chat(_) => Billing::Free,
                _ => Billing::Metered,
            }),
            review: Box::new(move || review.clone()),
            tried: Vec::new(),
        }
    }

    fn agent_on(model: Arc<dyn Model>) -> (tempfile::TempDir, Agent) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("repo")).unwrap();
        let ws = Workspace::new(&dir.path().join("repo"), false).unwrap();
        let a = Agent::new(
            model,
            Arc::new(Recorder::default()),
            ws,
            Settings::default(),
            None,
            &dir.path().join("t"),
            Box::new(crate::view::Plain::new(Box::new(std::io::sink()))),
        )
        .unwrap();
        (dir, a)
    }

    #[test]
    fn spent_usage_fails_over_mid_turn_resends_the_request_and_resumes_there() {
        let spent = Arc::new(RunsOut::default());
        let next = Scripted::new(vec![
            reply(
                "tool_use",
                json!([{"type": "tool_use", "id": "t1", "name": "read_file", "input": {"path": "missing.rs"}}]),
            ),
            reply("end_turn", json!([{"type": "text", "text": "Done."}])),
        ]);
        let (_dir, mut a) = agent_on(spent.clone());
        // The first fallback has no key; the second is taken.
        a.failover = Some(failover_over(
            &["anthropic:claude-x", "openai:gpt-b metered"],
            next.clone(),
            next.clone(),
            Review::Off,
        ));
        let end = a.turn("go", Origin::Human).unwrap();
        assert_eq!(end.text, "Done.");
        assert_eq!(*spent.sent.lock().unwrap(), 1, "spent once, never again");
        assert_eq!(next.seen.lock().unwrap().len(), 2);
        assert_eq!(a.settings.model_label(), "openai:gpt-b");
        assert_eq!(a.failover.as_ref().unwrap().tried, ["claude-opus-5-5"]);

        let text = std::fs::read_to_string(a.transcript_path()).unwrap();
        assert!(
            text.contains("\"reason\":\"failover: claude-opus-5-5 ran out of usage\""),
            "{text}"
        );
        let r = crate::resume::replay(&text).unwrap();
        assert_eq!(r.settings, a.settings);
        assert_eq!(r.history, a.history);
    }

    #[test]
    fn without_a_fallback_that_passes_the_turn_stops_and_says_why() {
        let spent: Arc<dyn Model> = Arc::new(RunsOut::default());
        let msg = |a: &mut Agent| format!("{:#}", a.turn("go", Origin::Human).unwrap_err());

        let (_d1, mut a) = agent_on(spent.clone());
        let e = msg(&mut a);
        assert!(
            e.contains("--no-failover") && e.contains("credit balance is too low"),
            "{e}"
        );

        let (_d2, mut a) = agent_on(spent.clone());
        a.failover = Some(failover_over(
            &[],
            spent.clone(),
            spent.clone(),
            Review::Off,
        ));
        let e = msg(&mut a);
        assert!(e.contains(NO_FALLBACKS), "{e}");

        // The reviewer's family, and free to metered without `metered`.
        let (_d3, mut a) = agent_on(spent.clone());
        a.failover = Some(failover_over(
            &["openai:gpt-b metered"],
            spent.clone(),
            spent.clone(),
            Review::Family(failover::Family::OpenAI),
        ));
        let e = msg(&mut a);
        assert!(e.contains("is the reviewer's family (OpenAI)"), "{e}");

        // Every fallback spent too: each tried once, then the turn stops.
        let (_d4, mut a) = agent_on(spent.clone());
        a.failover = Some(failover_over(
            &["openai:gpt-b metered", "ollama:qwen3"],
            spent.clone(),
            spent.clone(),
            Review::Off,
        ));
        let e = msg(&mut a);
        assert!(
            e.contains("openai:gpt-b ran out earlier this session"),
            "{e}"
        );
        assert!(e.contains("ollama:qwen3 is the model that ran out"), "{e}");
        assert_eq!(
            a.failover.as_ref().unwrap().tried,
            ["claude-opus-5-5", "openai:gpt-b", "ollama:qwen3"]
        );
    }

    fn reply(stop: &str, content: Value) -> Value {
        json!({"stop_reason": stop, "content": content,
            "usage": {"input_tokens": 10, "output_tokens": 5, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}})
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_read_only_session_offers_no_write_or_mcp_tools() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::new(dir.path(), true)
            .unwrap()
            .with_access(true, &[])
            .unwrap();
        let t = tool_list(&ws);
        let names: Vec<&str> = t
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["read_file", "bash"]);
        assert!(t[1]["description"].as_str().unwrap().contains("read-only"));
        let rw = Workspace::new(dir.path(), true).unwrap();
        assert_eq!(tool_list(&rw).as_array().unwrap().len(), 4);
    }

    #[test]
    fn step_lines_show_what_each_call_runs() {
        let l = |name, input: Value| step_label(name, &input, false);
        assert_eq!(l("git", json!({"args": ["diff", "--stat"]})), "diff --stat");
        assert_eq!(l("bash", json!({"command": "ls"})), "ls");
        assert_eq!(l("read_file", json!({"path": "a.rs"})), "a.rs");
    }

    #[test]
    fn read_only_without_the_sandbox_offers_read_file_and_git() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::new(dir.path(), false)
            .unwrap()
            .with_access(true, &[])
            .unwrap();
        let t = tool_list(&ws);
        let names: Vec<&str> = t
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["read_file", "git"]);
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
            None,
            &dir.path().join("t"),
            Box::new(crate::view::Plain::new(Box::new(std::io::sink()))),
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
        assert_eq!(results[1]["text"], "dizzi memory: a note");

        let tools = harness.tools.lock().unwrap();
        assert_eq!(
            (
                tools[0].tool_name.as_str(),
                tools[0].tool_input["command"].as_str()
            ),
            ("Bash", Some("echo hi > out.txt"))
        );
        assert_eq!(tools[0].host.as_deref(), Some("dizzi"));
        let stops = harness.stops.lock().unwrap();
        assert_eq!(stops[0].last_message.as_deref(), Some("Wrote out.txt."));
        assert!(!stops[0].stop_hook_active);
    }

    #[test]
    fn final_metric_claim_is_shown_in_the_next_turn_header() {
        let model = Scripted::new(vec![
            reply(
                "end_turn",
                json!([{"type": "text", "text": "Done.\nmetric: pass 73/124"}]),
            ),
            reply("end_turn", json!([{"type": "text", "text": "Continuing."}])),
        ]);
        let (dir, mut a) = agent(model.clone(), Arc::new(Recorder::default()));
        a.turn("run the benchmark", Origin::Human).unwrap();
        a.turn("continue", Origin::Human).unwrap();
        let seen = model.seen.lock().unwrap();
        let second_messages = seen[1]["messages"].as_array().unwrap();
        assert!(second_messages.iter().any(|message| {
            message["role"] == "system"
                && message["content"]
                    .as_str()
                    .is_some_and(|content| content.contains("numbers: pass 73/124"))
        }));
        assert!(seen[0]["system"][0]["text"]
            .as_str()
            .unwrap()
            .contains("metric: <name> <value>"));
        drop(seen);
        let transcript = std::fs::read_to_string(a.transcript.path()).unwrap();
        assert!(transcript.contains("\"metrics\":[{\"name\":\"pass\",\"value\":\"73/124\"}]"));
        drop(dir);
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
        assert_eq!(t.matches("\"subtype\":\"dizzi_header\"").count(), 4);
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
            .starts_with("dizzi workspace header"));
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
    fn the_gate_folds_the_models_copy_of_a_reread_but_dizzid_sees_it_raw() {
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
            "dizzid gets the raw output"
        );
        assert_eq!(a.gate.stats.gated_calls, 1);
        let t = std::fs::read_to_string(a.transcript_path()).unwrap();
        assert!(
            t.contains("\"subtype\":\"dizzi_gated\"") && t.contains("\"rule\":\"repeat-read\"")
        );
    }

    #[test]
    fn no_gating_disables_repeated_failure_nudges() {
        let bash = |id: &str| {
            reply(
                "tool_use",
                json!([{"type": "tool_use", "id": id, "name": "bash",
                "input": {"command": "exit 1", "timeout_secs": null, "full_output": null}}]),
            )
        };
        let model = Scripted::new(vec![
            bash("b1"),
            bash("b2"),
            reply("end_turn", json!([{"type": "text", "text": "Stopped."}])),
        ]);
        let (_d, mut a) = agent(model.clone(), Arc::new(Recorder::default()));
        a.gating = false;
        a.turn("run the failing command twice", Origin::Human)
            .unwrap();
        let seen = model.seen.lock().unwrap();
        let messages = seen[1]["messages"].as_array().unwrap();
        let prior_result = messages
            .iter()
            .flat_map(|message| message["content"].as_array().into_iter().flatten())
            .find(|block| block["type"] == "tool_result" && block["tool_use_id"] == "b1")
            .unwrap();
        assert_eq!(prior_result["content"], "[exit 1]");
        assert!(!prior_result["content"]
            .as_str()
            .unwrap()
            .contains("already failed"));
    }

    #[test]
    fn the_repos_agent_instructions_go_in_the_system_prompt() {
        let model = Scripted::new(vec![reply(
            "end_turn",
            json!([{"type": "text", "text": "ok"}]),
        )]);
        let (_d, mut a) = agent(model.clone(), Arc::new(Recorder::default()));
        std::fs::write(a.workspace.root.join("AGENTS.md"), "Use uv.").unwrap();
        // Read at session start: a fresh agent in this workspace sees it.
        let ws = Workspace::new(&a.workspace.root, false).unwrap();
        let user = Loaded {
            name: "~/.claude/CLAUDE.md".into(),
            text: "No em dashes.\n".into(),
            included: 0,
            cut_from: None,
        };
        let b = Agent::new(
            model.clone(),
            Arc::new(Recorder::default()),
            ws,
            Settings::default(),
            Some(user),
            &_d.path().join("t2"),
            Box::new(crate::view::Plain::new(Box::new(std::io::sink()))),
        )
        .unwrap();
        assert!(b.system.contains(
            "The human's own instructions for agents, in every repository (~/.claude/CLAUDE.md):\n\nNo em dashes.\n\n\nThe repository's instructions for agents (AGENTS.md):\n\nUse uv."
        ), "{}", b.system);
        let names: Vec<&str> = b.instructions.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, ["~/.claude/CLAUDE.md", "AGENTS.md"]);
        a.turn("hi", Origin::Human).unwrap();
    }

    /// A switch changes what the next request carries, never the stored
    /// history, and a resume switches at the same point.
    #[test]
    fn a_restart_starts_a_new_session_and_keeps_the_model_settings_and_workspace() {
        let model = Scripted::new(vec![
            reply("end_turn", json!([{"type": "text", "text": "one"}])),
            reply("end_turn", json!([{"type": "text", "text": "two"}])),
        ]);
        let (_d, mut a) = agent(model.clone(), Arc::new(Recorder::default()));
        a.header = false;
        a.turn("first", Origin::Human).unwrap();
        let (old_id, old_path) = (a.session_id.clone(), a.transcript_path());
        let old_lines = std::fs::read_to_string(&old_path).unwrap().lines().count();
        let interrupt = a.workspace.interrupt.flag();
        let settings = a.settings.clone();

        a.restart(None).unwrap();
        assert_ne!(a.session_id, old_id);
        assert_eq!(a.transcript_path().parent(), old_path.parent());
        assert_eq!((a.total, a.spent.len()), (Usage::default(), 0));
        assert_eq!(a.ledger().step, 0);
        assert_eq!(a.settings, settings);
        assert!(!a.header, "the flags carry over");
        assert!(
            Arc::ptr_eq(&interrupt, &a.workspace.interrupt.flag()),
            "Ctrl-C still reaches the session"
        );
        let new = std::fs::read_to_string(a.transcript_path()).unwrap();
        assert_eq!(new.lines().count(), 1);
        assert!(new.contains(r#""subtype":"dizzi_session""#) && new.contains(&a.session_id));
        assert!(
            new.contains("dizzi: write predict: lines"),
            "dizzid was told it started"
        );
        assert_eq!(
            std::fs::read_to_string(&old_path).unwrap().lines().count(),
            old_lines,
            "the old transcript is left as it was"
        );

        a.turn("second", Origin::Human).unwrap();
        let seen = model.seen.lock().unwrap();
        let sent = seen[1]["messages"].to_string();
        assert_eq!(seen[1]["messages"].as_array().unwrap().len(), 1);
        assert!(sent.contains("second") && !sent.contains("first"), "{sent}");
    }

    /// `/resume`: after a `/clear`, the first session is taken up again in
    /// place, and its next request is the one it would have sent had it
    /// never been left.
    #[test]
    fn a_reopened_session_sends_what_it_would_have_sent_had_it_never_been_left() {
        let model = Scripted::new(vec![
            reply(
                "end_turn",
                json!([{"type": "thinking", "thinking": "", "signature": "sig-1"},
                    {"type": "text", "text": "one"}]),
            ),
            reply("end_turn", json!([{"type": "text", "text": "elsewhere"}])),
            reply("end_turn", json!([{"type": "text", "text": "two"}])),
        ]);
        let (_d, mut a) = agent(model.clone(), Arc::new(Recorder::default()));
        a.header = false;
        a.turn("first", Origin::Human).unwrap();
        let (first_id, first_path) = (a.session_id.clone(), a.transcript_path());
        let (history, total) = (a.history.clone(), a.total);
        let interrupt = a.workspace.interrupt.flag();

        a.restart(None).unwrap();
        a.turn("other", Origin::Human).unwrap();
        let replay =
            |p: &std::path::Path| crate::resume::replay(&std::fs::read_to_string(p).unwrap());

        let same = replay(&a.transcript_path()).unwrap();
        let e = a.reopen(model.clone(), same).unwrap_err().to_string();
        assert!(e.contains("already"), "{e}");

        let mut elsewhere = replay(&first_path).unwrap();
        elsewhere.cwd = "/somewhere/else".into();
        let e = a.reopen(model.clone(), elsewhere).unwrap_err().to_string();
        assert!(e.contains("/somewhere/else"), "{e}");

        let mut other_tools = replay(&first_path).unwrap();
        other_tools.mcp.push(crate::mcp::McpTool {
            name: "mcp__s__t".into(),
            server: "s".into(),
            tool: "t".into(),
            definition: json!({}),
        });
        let e = a
            .reopen(model.clone(), other_tools)
            .unwrap_err()
            .to_string();
        assert!(e.contains("MCP"), "{e}");
        let left_id = a.session_id.clone();
        assert_ne!(
            left_id, first_id,
            "a refused reopen leaves the session as it was"
        );

        a.reopen(model.clone(), replay(&first_path).unwrap())
            .unwrap();
        assert_eq!(a.session_id, first_id);
        assert_eq!(a.transcript_path(), first_path);
        assert_eq!((&a.history, a.total), (&history, total));
        assert!(!a.header, "the flags carry over");
        assert!(Arc::ptr_eq(&interrupt, &a.workspace.interrupt.flag()));

        a.turn("second", Origin::Human).unwrap();
        let seen = model.seen.lock().unwrap();
        let sent = seen[2]["messages"].to_string();
        assert!(sent.contains("first") && sent.contains("sig-1"), "{sent}");
        assert!(sent.contains("second") && !sent.contains("other"), "{sent}");
        let r = replay(&first_path).unwrap();
        assert_eq!(
            (r.prompts, r.last_prompt.as_deref()),
            (2, Some("second")),
            "the turn went to the reopened session's transcript"
        );
    }

    #[test]
    fn live_mcp_changes_reach_the_next_request_and_replay_including_removal() {
        let model = Scripted::new(
            (0..2)
                .map(|_| reply("end_turn", json!([{"type":"text","text":"ok"}])))
                .collect(),
        );
        let (_dir, mut a) = agent(model.clone(), Arc::new(Recorder::default()));
        let replay = |a: &Agent| {
            crate::resume::replay(&std::fs::read_to_string(a.transcript_path()).unwrap()).unwrap()
        };
        let original = a.system.clone();
        let mut mcp = crate::mcp::Mcp::none();
        mcp.tools.push(crate::mcp::McpTool {
            name: "mcp__s__t".into(), server: "s".into(), tool: "t".into(),
            definition: json!({"name":"mcp__s__t","description":"test","input_schema":{"type":"object"}}),
        });
        a.replace_mcp(mcp).unwrap();
        a.turn("first", Origin::Human).unwrap();
        assert!(model.seen.lock().unwrap()[0]["tools"]
            .to_string()
            .contains("mcp__s__t"));
        assert!(a.system.contains("s (1)"));
        assert_eq!(replay(&a).system, a.system);
        assert_eq!(replay(&a).mcp, a.workspace.mcp.tools);
        a.replace_mcp(crate::mcp::Mcp::none()).unwrap();
        a.turn("second", Origin::Human).unwrap();
        assert!(!model.seen.lock().unwrap()[1]["tools"]
            .to_string()
            .contains("mcp__s__t"));
        assert_eq!(replay(&a).system, original);
        assert!(replay(&a).mcp.is_empty());
        assert_eq!(replay(&a).prompts, 2);
    }

    #[test]
    fn a_switch_is_recorded_and_resumes_at_the_same_point() {
        let model = Scripted::new(vec![
            reply(
                "end_turn",
                json!([{"type": "thinking", "thinking": "", "signature": "sig-1"},
                    {"type": "text", "text": "One."}]),
            ),
            reply("end_turn", json!([{"type": "text", "text": "Two."}])),
        ]);
        let (_dir, mut a) = agent(model.clone(), Arc::new(Recorder::default()));
        a.turn("first", Origin::Human).unwrap();
        let before = a.history.clone();
        let local = Settings {
            provider: crate::api::Provider::Chat("ollama".into()),
            model: "qwen3:4b".into(),
            effort: crate::api::Effort::Low,
            ..a.settings.clone()
        };
        let no_web = Settings {
            web: false,
            ..local.clone()
        };
        assert!(a.switch(model.clone(), no_web).is_err());
        a.switch(model.clone(), local.clone()).unwrap();
        assert_eq!(a.history.messages(), before.messages());
        a.turn("second", Origin::Human).unwrap();

        let seen = model.seen.lock().unwrap();
        let roles = |b: &Value| -> Vec<String> {
            b["messages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["role"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(roles(&seen[0]), ["user", "system"]);
        // The new model has no turn-scoped headers: the old one is cleared
        // and the new one ends the user message.
        assert_eq!(roles(&seen[1]), ["user", "assistant", "user"]);
        let last = &seen[1]["messages"][2]["content"];
        assert_eq!(last[0]["text"], "second");
        assert!(last[1]["text"].as_str().unwrap().contains("second"));
        assert!(!seen[1]["tools"].to_string().contains("web_search"));
        // The thinking stays in the history and the request: the API drops
        // what a model cannot read.
        assert_eq!(seen[1]["messages"][1]["content"][0]["signature"], "sig-1");
        drop(seen);
        assert_eq!(a.spent.len(), 2);
        assert_eq!(a.spent[1].model, "qwen3:4b");

        let text = std::fs::read_to_string(a.transcript_path()).unwrap();
        assert!(text.contains("\"subtype\":\"dizzi_settings\""));
        let r = crate::resume::replay(&text).unwrap();
        assert_eq!(r.settings, local);
        assert_eq!(r.history, a.history);
        assert_eq!((&r.total, &r.spent), (&a.total, &a.spent));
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
        // A transcript written before the rename from noesis reads the same.
        assert!(text.contains("\"subtype\":\"dizzi_header\""));
        let old = text.replace("\"subtype\":\"dizzi_", "\"subtype\":\"noesis_");
        let o = crate::resume::replay(&old).unwrap();
        assert_eq!(
            (&o.history, &o.ledger, o.prompts),
            (&r.history, &r.ledger, r.prompts)
        );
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
            Box::new(crate::view::Plain::new(Box::new(std::io::sink()))),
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
        assert!(ask.starts_with("dizzi workspace header"), "{ask}");
        assert!(
            ask.contains("dizzi nap: this conversation has reached 5010 tokens"),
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
            Box::new(crate::view::Plain::new(Box::new(std::io::sink()))),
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
        fn send(
            &self,
            req: &Request,
            stop: &AtomicBool,
            _: &mut dyn FnMut(Shown),
        ) -> Result<Value> {
            self.seen.lock().unwrap().push(crate::anthropic::body(req));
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
            None,
            &dir.path().join("t"),
            Box::new(crate::view::Plain::new(Box::new(std::io::sink()))),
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
