# Dizzi's own agent loop (Phase 2, tracer bullet)

Status: **tracer bullet built 2026-11-24**: `dizzi run`. The workspace header (section 5) and the output gate (section 6) were added 2026-11-25.
Decision: [D3](decisions.md#d3-phasing-host-inside-existing-harnesses-first---accepted) was amended on 2026-11-24 to start Phase 2 now, as a tracer bullet judged on real tasks. Before, it waited for Phase 1 data.

## Why now

D3 said to build Phase 2 once Phase 1 metrics justified it and the host became the limit. Two things changed the call:
- **Phase 1 data comes slowly.** dizzid sees about 1 or 2 of the human's sessions a day, so the A/B comparisons for items 2, 5 and 6 will take months.
- **The host is already the limit for the ideas Phase 2 exists for.** [Spike O5](spikes/o5-hook-surface.md) found that hooks cannot do these:
  - render a workspace header instead of an accumulating transcript (1.1)
  - gate or rewrite tool output (8.2, 8.3)
  - replace compaction with naps (13.3)

A tracer bullet tests the Phase 2 bet directly: is dizzi's own loop good enough for real work, and do its mechanisms help? It does that by running real tasks side by side with Claude Code.

## What it is

`dizzi run` in a repo starts a REPL. `dizzi run -p "<prompt>"` runs one prompt and exits.

| Part | Path | What it does |
|---|---|---|
| Model | `crates/dizzi-loop/src/api.rs` | Provider-neutral: the `Model` trait takes a `Request` (settings, system prompt, dizzi's tools, history), and `Settings` names the provider, model, effort (`low` to `max`) and web tools. A provider's `Caps` say what a model can do (web tools, turn-scoped system messages). The history stays in the Messages API's shape, which the transcript and resume already use; each provider translates at its edge. `--model provider:model`, or a bare Anthropic name. Accounts tokens and cost. |
| Anthropic | `crates/dizzi-loop/src/anthropic.rs`, `sse.rs` | The Messages API over raw HTTP, since Rust has no official SDK. API version `2026-10-21`. Adds thinking, effort, caching, fallbacks and the web tools. The key is `ANTHROPIC_API_KEY`, else `~/.dizzi/anthropic-key` (what the setup guide saves); the variable wins. |
| Setup | `crates/dizzi-loop/src/setup.rs`, `providers.rs`; `crates/dizzi-cli/src/guide.rs`, `guide_term.rs` | The guided provider setup (below). `setup.rs` holds its pure rules: the providers offered (Anthropic, OpenAI, Ollama, and the hosts OpenRouter, Groq, Together, LM Studio or a custom one), the model-list request that checks a key, what a list means, the `providers.toml` edit and what counts as set up. `providers.rs` lists the models, saves keys (0600, replaced in one step) and tables (comments and prices kept) and removes them. `guide.rs` is the wizard as a pure state machine; `guide_term.rs` draws it and runs its checks. |
| Chat | `crates/dizzi-loop/src/chat.rs`, `providers.rs` | Any OpenAI-compatible Chat Completions host (Ollama, OpenRouter, Together, Groq, vLLM, LM Studio): `--model <host>:<model>`, e.g. `ollama:qwen3:4b`. Translates the history to Chat messages (tool results become `tool` messages) and the streamed chunks back to a Messages-shaped answer (pure). The model's reasoning is kept in the transcript as a `reasoning` block and never sent back. Hosts are tables in `~/.dizzi/providers.toml` (`base_url`, `reasoning_effort`, `free`, `prices`); `ollama` is built in at `localhost:11434`, free, with effort not sent. A host's key is `~/.dizzi/<host>-key`. No web tools; the header ends the user message. A response without token counts is recorded as `unreported` and is not priced. Ollama cuts a prompt longer than its context length without saying so, and its `/v1` API cannot set that length per request: run it with `OLLAMA_CONTEXT_LENGTH` well above dizzi's prompt (the system prompt alone is several thousand tokens). |
| OpenAI | `crates/dizzi-loop/src/responses.rs`, `providers.rs` | OpenAI's Responses API: `--model openai:<model>`. Stateless: every request carries the whole history with `store: false`, so resume needs only the transcript. Translates the history to input items (tool calls become `function_call`, results `function_call_output`) and the streamed events back to a Messages-shaped answer (pure). Reasoning comes back encrypted (`include: ["reasoning.encrypted_content"]`), is kept in the transcript as a `reasoning` block as it came, and is sent back, without its `id`, so the model keeps its reasoning across tool calls; a Chat host's text-only `reasoning` blocks are never sent. `--effort` is `reasoning.effort` (low to xhigh; max is refused at startup). The key is `~/.dizzi/openai-key`. `[openai]` in `providers.toml` takes `prices` (none are built in, so cost shows "price unknown" until set), `reasoning_effort = false` for a model that does not reason (the API refuses `reasoning` there), and `base_url` for another host that serves the Responses API (Ollama does, at `localhost:11434/v1`), which then needs no key. No web tools yet; the header ends the user message. |
| HTTP | `crates/dizzi-loop/src/http.rs` | The streaming POST both providers use: retries 408, 409, 429, 5xx, dropped connections and broken streams, honoring `retry-after`. |
| Tools | `crates/dizzi-loop/src/tools.rs` | `read_file`, `write_file`, `edit_file` (one exact match) and `bash`. Each has a strict schema. File tools stay inside the workspace, symlinks included. |
| Sandbox | same | `bash` runs under Seatbelt (`sandbox-exec`): writes are allowed only in the workspace, temporary directories and tool caches. Off macOS it refuses to run without `--no-sandbox`. `--read-only` removes the write tools and MCP and keeps bash's writes to temporary directories (the workspace is denied last, so a repo under a temporary directory stays unwritten); read-only with `--no-sandbox` has no bash at all, and a `git` tool runs `diff`, `show`, `log`, `status`, `grep`, `ls-files` and `rev-parse`, refusing options that write files, read outside the repo or run programs (abbreviations included) and arguments naming paths outside the workspace. Its commands never see `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN`: the loop reads the key at startup, and a command that could print it would put it in the conversation. A task whose tests call the API needs the key passed some other way. Reads are allowed anywhere except dizzi's own key files, `~/.dizzi/*-key`. Tool calls missing a required text field, or whose arguments are not a JSON object (a Chat model can send either), are refused with the reason rather than run with empty values. |
| TranscriptSink | `crates/dizzi-loop/src/transcript.rs` | `~/.dizzi/sessions/<session>.jsonl`, mode 0600, in Claude Code's shape, so dizzid's readers (predictions, prompts, sleep, the reports) work unchanged. Injected text is `isMeta`. Each response is recorded with the model that answered, its stop reason and its usage, so a report can price a session. The first entry (`dizzi_session`) holds the system prompt as sent, the settings and the workspace, and each header entry the ledger it was rendered from, so a session can resume. |
| MCP | `crates/dizzi-loop/src/mcp/`, `crates/dizzi-cli/src/mcp.rs` | The MCP servers in `~/.dizzi/mcp.toml`, their tools offered next to dizzi's own (section "MCP"). `dizzi mcp import` absorbs them from Claude Code and Codex. |
| Harness | `crates/dizzi-loop/src/harness.rs` | dizzid over the same RPCs the hooks send. |
| AgentLoop | `crates/dizzi-loop/src/agent.rs` | The turn loop. |
| OutputGate | `crates/dizzi-loop/src/gating.rs` | What of each tool output enters the conversation (section 6). Pure. |
| WorkspaceHeader | `crates/dizzi-loop/src/header.rs` | The header's ledger and renderer (pure), and the git read for its body state (section 5). |
| History | `crates/dizzi-loop/src/history.rs` | The messages as the API receives them (pure). The loop and resume both build them through it. |
| Resume | `crates/dizzi-loop/src/resume.rs` | A session rebuilt from its transcript (pure). |
| Nap | `crates/dizzi-loop/src/nap.rs` | When a nap is due, and the texts of the checkpoint request and the wake (pure). |
| REPL | `crates/dizzi-cli/src/run.rs` | Input, background review, cost lines, `--resume`, `/model`, `/effort`, `/theme`, `/new` (`/clear`) and `/resume`. |
| LineEditor | `crates/dizzi-cli/src/editor.rs`, `prompt.rs` | The prompt at a terminal: the message, its cursor, history and layout (pure), and the raw-mode terminal that draws it. |
| View | `crates/dizzi-loop/src/view.rs` | What a turn shows, as events (text, a call started and ended, a note), and `Plain`, which writes them as lines. |
| FocusView | `crates/dizzi-cli/src/focus.rs`, `gutter.rs`, `mascot.rs`, `tty.rs` | The turn at a terminal: the gutter view (the default: steps, text and a receipt printed once into scrollback under a live region; `gutter.rs`, pure) or the classic live box and its one-line summary (pure frame), the mascot's faces, and the terminal mode while a turn runs. |

### The loop

- **The request.** Default model `claude-opus-5-5` with adaptive thinking and effort `high`, `max_tokens` 64000, streamed.
- **Streaming.** Text prints as it is written; thinking and each tool call show as one marker line (`[thinking]`, `[tool: bash]`) when they start. The events are assembled into the message a non-streaming request would return (`dizzi_loop::sse`), so the history, transcript, caching and preserved thinking are unchanged. A stream that breaks or ends without `message_stop`, or an overloaded error mid-stream, sends the whole request again (up to 3 times) and says so; the broken attempt never enters the conversation. An unknown delta type or a tool input that is not valid JSON fails the turn instead of being guessed at; an input cut off at `max_tokens` becomes `{}`, and that call is never run. A silent connection is dropped after 5 minutes (the API pings while it streams).
- **No eager tool input yet.** Tool inputs arrive whole, validated by `strict: true`. `eager_input_streaming` would show a large `write_file` as it is written, but turns that validation off; it waits until it is checked against the real API. Prompt caching is automatic (`cache_control` on the request). `fallbacks: "default"` is set for the models that support it, so a policy decline is retried on a fallback model chosen by category.
- **Instructions for agents** (`crates/dizzi-loop/src/instructions.rs`). The system prompt carries two files, as Claude Code and Codex read them:
  - **The human's own, for every repository:** `~/.dizzi/AGENTS.md` if it exists, else Claude Code's user file, `$CLAUDE_CONFIG_DIR/CLAUDE.md` (else `~/.claude/CLAUDE.md`). So by default `dizzi run` follows exactly what Claude Code would in the same shell, which also keeps the side-by-side comparison fair. Cut at 40,000 characters.
  - **The repository's:** its `AGENTS.md`, else `CLAUDE.md`, at the root. Cut at 20,000 characters.
  - **Includes:** a line that is only `@<path>` is replaced by that file, up to 5 levels deep; `~/` is the home directory and a relative path is from the including file. Lines in code fences are left alone. An unreadable file, a loop or a sixth level is named in place, never dropped silently.
  - The startup line names what was loaded (`instructions: ~/.claude/CLAUDE.md (+2 included), AGENTS.md`) and says so if one was cut. A resumed session reuses its recorded system prompt, so edits apply to new sessions.
- **History is append-only.** The model's content goes back exactly as it came, thinking blocks included. That's what preserved thinking requires.
- **Resume.** `dizzi run --resume [SESSION]` continues a session (without an id, the newest one in this workspace), under the same id and appending to the same transcript. The history is replayed from the transcript through the same code that built it, so the next request extends the last one byte for byte: checked against the real API, the resumed request read the whole earlier prefix from the cache, and the earlier thinking was accepted.
  - The recorded system prompt is reused, not rebuilt, so a changed `AGENTS.md` or new dizzid context does not apply until a new session. dizzid is not sent a second session start.
  - Model, effort and max tokens carry over unless given; given ones are a switch (below), recorded like `/model` and `/effort`. Switches the session made are replayed at the point they were made, so it resumes on the model it last ran on.
  - A session resumes only from the workspace it ran in. A transcript written before resume existed, or one that does not replay exactly as it was sent, is refused rather than patched.
  - The header's ledger comes back from the last header entry; tool calls run after it (a session that crashed mid-turn) are not in it. The output gate starts empty, so a file read before the resume is shown whole once more.
- **Themes.** `/theme` lists the themes, the current one marked, and `/theme name` redraws in it from the next line; the prompt's menu completes the names.
- **The last settings.** A new session starts on the model, effort and theme the last session ran with (`~/.dizzi/last.json`, written at start and on each `/model`, `/effort` and `/theme`). Flags, `DIZZI_THEME` and a resumed session's own settings win over it. A file that does not read is said and set aside; it never stops a run.
- **Setting up a provider.** A first run with nothing set up (no `ANTHROPIC_API_KEY`, no `~/.dizzi/anthropic-key` or `openai-key`, no table in `providers.toml`; Ollama alone does not count) opens a guide instead of stopping on the missing key. It asks one thing at a time in the scrollback, with the prompt's `›` menus: a provider, then its key (shown as dots), then a model and effort. `/providers` in a session, and `dizzi providers` outside one, open it on a list of every provider, each checked live, to add one, fix one whose check fails, or remove one.
  - A key is checked by listing the provider's models (`GET /v1/models`; no tokens spent) and saved only when that passes; a refusal shows the provider's own words and writes nothing. A server on this machine (Ollama, LM Studio) needs no key; when nothing answers, the guide says how to start it and looks again on Enter.
  - What it writes: the key to `~/.dizzi/<provider>-key` (0600), and for a host a `[name]` table in `providers.toml` (`base_url`, and `free` for LM Studio), the rest of the file kept. Removing deletes exactly those; the provider in use cannot be removed (switch with `/model` first), nor a key that lives in the environment.
  - The model picked is where the session starts (first run), what it switches to as `/model` would (`/providers`, which also offers to keep the current one), or where new sessions start (`dizzi providers`, written to `last.json`). The model list shows dizzi's prices; a provider with none says so, and Ollama's step repeats its context-length warning.
  - Only at a terminal: `-p`, a pipe or `--plain` keep the error, which names `dizzi providers`. `DIZZI_SETUP=off` turns the first-run guide off (its ablation); `/providers` still works.
  - Checked live (2026-12-03) in a pseudo-terminal against a stub API: a first run refused a wrong key without saving it, saved the right one 0600, and the session's first turn went out with it; `/providers` added a custom host, wrote its table and key, and removed both.
- **Switching model and effort.** In the REPL, `/model provider:model` and `/effort low|medium|high|xhigh|max` switch from the next request; without an argument, `/effort` shows the current one and `/model` opens its picker (below). The prompt's status row shows the model and effort (`[-_-]ᶻ   claude-sonnet-5-5 · high`; just the model where no effort is sent). Only these words, `/providers`, `/failover`, `/theme`, `/new`, `/clear`, `/resume` and `/exit` are commands; any other line, one starting with a path included, is a prompt.
  - A switch is refused before it happens if the new provider cannot be built (no key), has no level for the current effort (`max` on OpenAI or a Chat host: change `/effort` first), or `/effort` asks for one a host is not sent.
  - Each switch is a `dizzi_settings` transcript entry (provider, model, effort, max tokens, web), which resume replays in place.
  - The stored history never changes on a switch. Each provider sends what the new model can take, at its edge: `history::portable` clears headers the API would have cleared and ends the user message with a pending one where the model has no turn-scoped system messages, and turns provider-run web calls and results into text where it has no web tools (search results as title and URL, a fetch as its text, code execution as its stdout). Anthropic leaves out other providers' `reasoning` blocks and wraps arguments that were not JSON; Chat hosts and the Responses API already leave out reasoning that is not theirs. Claude thinking goes to every Claude model as it was: the API drops what a model cannot read, and stripping it would lose it for a switch back. Because the history is untouched, switching back sends the original again and the prompt cache still matches.
  - The web tools stay fixed for the session (a switch keeps `web`; a model without them just does not get them). Cost is kept per model, each at its own price; a session with an unpriced share shows the priced part with `+?` (`~$0.03+?`).
  - Checked live (2026-12-02): one REPL session went `ollama:qwen3:4b` (read a file), then `claude-sonnet-5-5` on the real API (edited and ran it, answering from the Ollama-made history), then `openai:qwen3:4b` over Ollama's Responses API (answered from the Anthropic-made history), ending `~$0.03+?`; resuming it came back on `openai:qwen3:4b · effort low`. A Sonnet session that searched the web, switched to `ollama:qwen3:4b`, answered from the search results carried as text.
- **Failover** ([docs/failover.md](failover.md)). When a model's usage is spent (a quota, credit, a plan limit, or a `retry-after` over 60 s), the request is not retried: it goes again on the first fallback in `~/.dizzi/failover.toml` that passes every check, from the next request on, recorded as a switch with its reason and said on its own line. No fallbacks, or none that pass, stops the turn and says what ran out and why each was skipped. `/failover` lists them; `/failover add provider:model [metered] [context=N]`, `remove N` and `clear` edit the file, which every session reads when usage runs out. `--no-failover` is the ablation; sessions dizzid launches (review, sleep, fixes) run with it, and `dizzi bench` runs each task in a fresh home with no fallbacks.
- **`/new` (or `/clear`).** Starts a brand new session in the REPL without leaving it: the old session's cost line is printed, then a new id, transcript and dizzid session start, with the instruction files read again and an empty history, ledger, output gate and cost (`Agent::restart`). The model, effort, flags, MCP connections and Ctrl-C handling carry over; the MCP tool list stays the same. Everything new is made before the old session is let go, so an error leaves it in place. A review's findings that arrive for the cleared session are dropped, never run in the new one. The old transcript is left as it was, so it can still be resumed.
- **The pickers.** At a terminal, `/model` and `/resume` (Enter on the bare command, or a space after it) open a menu of their arguments under the prompt: Up and Down pick, Tab completes, Enter runs, and typing narrows it to choices that start with what is typed, then those that hold it anywhere (any case), so `/model sonnet` finds `anthropic:claude-sonnet-...`. `/model` lists `provider:model` for every model each set-up provider lists (`GET /v1/models`, as the guide checks them; Ollama too when it is running), the one in use marked `(current)`; the listing runs in the background from the first prompt, the picker says so until it lands, and a provider that did not list is named in the picker's last row. `/resume` lists the ten newest sessions here but this one, each row as the list below shows it, and picks by the full id; older ones are counted, and an id prefix still takes any. A menu longer than eight rows scrolls with the pick. `--no-complete` is the ablation: the commands, `/effort`'s levels and `/theme`'s names still complete, and the bare commands print as below.
- **`/resume`.** Alone, it lists the ten newest sessions in this workspace, newest first: a number, how long ago it last changed, a short id, its prompt count and the first line of its first prompt, the current one marked `(this one)`. The listing reads each transcript without replaying it (`resume::outline`). `/resume N` takes up the Nth of that list, and `/resume PREFIX` (three characters or more) any session here whose id starts with it (a prefix shared by two is refused with both ids). One or two digits are always a number in the list, so one past its end is refused rather than taken as the start of an id.
  - Taking one up prints the current session's cost line, then replays the chosen transcript exactly as `dizzi run --resume` does and swaps it in (`Agent::reopen`): its id, transcript, system prompt, history, ledger, cost and settings, so it goes on with the model and effort it last ran on, and the next request extends its last one byte for byte. The flags, workspace, MCP connections and Ctrl-C handling carry over; the output gate starts empty.
  - Refused, leaving the current session as it was: the current session itself, a session from another workspace, a transcript that does not replay, a session with the web tools under `--no-web`, a provider that cannot be built, and a session recorded with other MCP tools than this run's (those are fixed for a session; `dizzi run --resume ID` starts it with its own).
  - A review's findings for the session left are dropped, as after `/new`.
- **`tool_use`.** The loop runs each call, then sends back all results in one user message. Context dizzid adds after a call (a surprise, a memory, an intention) follows them as text.
- **`max_tokens` with a call in it.** The calls are not run; each gets an error result asking the model to retry in smaller steps.
- **`refusal`.** Requests ask for server-side fallbacks (`fallbacks: "default"`), so a policy decline is usually answered by a fallback model in the same response. When the server does not fall back (observed on cyber-category refusals in a conversation that had already fallen back once), dizzi sends the same request again, unchanged, to `stop_details.recommended_model` or else Claude Opus 4.8, with the refusal's `fallback_credit_token` (beta `fallback-credit-2026-07-01`) so the cached history bills at cache-read rates; a credit the server refuses is dropped and the retry sent without it. The declined attempt's tokens are added to the turn's usage, since it was billed, though they are priced at the session model's rates. A refusal from the fallback model itself is final: the turn ends with nothing run, and the unanswered calls get "not run" results before the next prompt.
- **End of turn.** The loop asks dizzid's gate whether the turn may stop.
  - A block comes back to the model as "Stop hook feedback", and the next stop carries `stop_hook_active`, as in Claude Code.
  - After the turn, it goes to `review.turn` in the background. Findings start a continuation with `stop_hook_active`, and that turn also goes to review, which is how dizzid links it as the fix turn.
- **The output gate.** Each tool result passes through the gate before it enters the conversation (section 6). dizzid, the evidence gate and the header see the raw output.
- **The workspace header.** Before every request the loop renders the header and adds it after the last user message (section 5).
- **The prompt.** At a terminal, a small line editor reads the message, in raw mode only while the human types. A message can be any length and span lines: a paste keeps its newlines (bracketed paste, or for a terminal without it, an Enter with more input already waiting), and `\` or Alt before Enter, or Ctrl-J, starts a new line. Arrows, Home and End (Ctrl-A, Ctrl-E), Ctrl-U and Ctrl-W edit it; Up and Down walk this session's prompts. Ctrl-C clears what was typed, and on an empty prompt counts toward quitting; Ctrl-D on an empty prompt quits. A review's wake that arrives mid-message takes the prompt off the screen, runs its turn, and the message is shown again after. Piped input is read a line at a time, one prompt per line, as before.
  - **Its layout.** A status row (the face, its z's, the model and effort, and a key hint at the right edge where it fits), then the message: `› ` before the first row and the same two columns before every other, whether wrapped or after a newline, so the text has the terminal's full width. Rows wrap at spaces; a word wider than a row breaks where the row ends (`editor::layout`, pure). A sent message stays in scrollback under its status row, without the hint (in the gutter view, the default, the status row is a rule that also carries the context and the session's cost, and a sent message is replaced by its "you" band: `▌ you` in the gutter and the text on a tinted band painted to the terminal's edge); the Ctrl-C note takes the prompt off the screen and draws it again below, so no stale copy stays.
  - **The z's breathe.** While the prompt waits, the z's beside the face build up one at a time, each fainter than the one before, rest, and fade (`mascot::breath`, pure): a frame every 0.9s, in a fixed three columns so nothing after them moves. A key stills them, and they start again 2.5s after the last one. Each frame is one write inside synchronized output, so it never flickers. Without color they stay still; the banner and the exit line never move.
  - Why not the terminal's own line mode: a paste became one turn per line, and macOS holds a line at 1024 bytes, so a longer pasted line never arrived and the REPL hung.
- **The turn on screen, the gutter view** (the default at a terminal; `--ui classic` or `DIZZI_UI=classic` draws the live box below instead, its ablation). Everything a turn prints goes into scrollback once, in order, and is never redrawn; a 7-column gutter says who is speaking (`gutter.rs`, pure):
  - Each finished step as a row: its mark in the gutter, the tool's short name, its target padded so short targets' results line up, what came of it (a failure in red), and its time when half a second or more. A step still running when the turn ends prints as cut short.
  - The model's text as it streams, settled at block boundaries (`gutter::Composer`): a paragraph, list or table at the blank line after it, a code block line by line. A blank line is kept only when something follows it, and prose and code always have one between them.
  - Prose past the gutter, rendered as below but with tables as columns without `│` (each row a record under the column names when the table does not fit), a rule under level 1 and 2 headings, and accent bullets. Code blocks start at column 0 with no fences, on a band painted with an erase to the end of the line, so a copy has no leading or trailing spaces and a narrower terminal does not break the band in two; a `diff` block's added and removed lines get their own bands. Without color, code keeps its fences.
  - Under what has printed, a live region redrawn in place: the text not yet settled, the running step with the last 3 lines of its output, and a status rule with `[o_o]`, a spinner, the steps and time so far, and the keys.
  - When the turn ends, one receipt line: the face in the gutter, then steps, time, cost and the verdict with its reason (`verified · python3 -m unittest passed after the last edit`), then dizzi's notes and the gate's line. The banner is two lines, naming only the settings that differ from the defaults. Text that did not stream (a provider that sends it whole) prints before the receipt.
- **The turn on screen, the classic view.** The loop emits events (`dizzi_loop::view`); how they look is the view's. In the classic view a turn runs in one live box: each call as a step with what it did (`+4 -2`, `84 lines`, a command's last line of output), the running one with a spinner, its time and the last 3 lines of its output as they arrive, and the model's text as it is written. When the turn ends the box is replaced by one line, and the answer prints below it, wrapped at spaces:
  - `[^_^] 6 steps · 19s · ~$0.06 · ctx 46.0k · session ~$0.21 · verified`

    ![a turn running in the gutter view](assets/dizzi-turn.png)
    ![the finished turn: its steps, the answer, then the receipt](assets/dizzi-done.png)

    Rendered from a real session by `scripts/demo/demo.sh`, which records `dizzi run` in a pseudo-terminal and redraws it.
  - A summary too wide for the terminal puts its verdict on a line of its own, so it never breaks mid-phrase; the line of commands under the banner fits 80 columns.
  - The face is the mascot's, and says how the turn left the work: `[^_^]` a check passed after the last edit, `[°_°]` code changed after the last passing check, `[x_x]` interrupted, declined or out of steps, `[-_-]` nothing edited. The prompt shows the same face until the next turn; `[o_o]` is the live box's.
  - While a turn runs the terminal's echo and line buffering are off and its signals on: Ctrl-C still interrupts, and what the human types waits, unseen, and appears in the prompt when the turn ends. The exit (including two Ctrl-Cs) puts the terminal mode and the cursor back.
  - **Answers render their markdown like a preview** (`crates/dizzi-cli/src/markdown.rs`, pure; laid out by `focus::answer`). Inline: `**bold**`, `*italic*` / `_italic_`, `***both***` and `~~struck~~`, paired as CommonMark pairs delimiter runs; `` `code` `` as a highlighted span; backslash escapes as their character; footnote references as a dimmed `[n]`, numbered by where each footnote first shows; and URLs (bare, `<url>`, and `[text](url)`, shown as `text (url)`) underlined and as OSC 8 hyperlinks, so a click opens them in terminals that support it while the URL stays visible text for those that do not. Trailing punctuation and a closing bracket the URL did not open are left out of it. A marker without its partner on the same line stays as typed (`2 ** 3`, `src/**/*.rs`), and so, stricter than CommonMark, do `*` and `_` next to a `/` (`src/*/x/*.rs`), a single `*` inside a word (`a*b*c`), `_` inside a word (`snake_case`) and a reference to a footnote the answer does not define. Blocks: headings without their `#`s (levels 1 and 2 colored, deeper ones bold), and a paragraph underlined with `===` or `---` as a heading of level 1 or 2, as CommonMark reads it; rules as a faint line across the width; quotes with a bar per depth on every wrapped line; list items with a dimmed bullet per depth or their number right-aligned within their list, and `[ ]` / `[x]` tasks as a box; footnote definitions as `[n] text`; GFM tables as aligned columns, the header bold over a rule, columns narrowed and their cells wrapped at spaces when the table is too wide, and the table as typed when even its longest words do not fit. Code blocks (fenced with 3 or more `` ` `` or `~`, closed by a fence of the same character at least as long; one never closed runs to the end) are left as written with their fences dimmed, in the plain path too, and a URL is never broken by the wrap. Each line is parsed first and wrapped by what is visible, so a styled phrase or a link that wraps keeps its style. The live box shows the text with its inline markers removed. Pipes, `--plain` and `NO_COLOR` get the raw text.
  - Checked in a pty against `ollama:qwen3:4b` (2026-12-02): an answer of `**Bold words** \`cargo test\` https://example.com/docs` printed bold, highlighted and as a hyperlink with no markers left; `/clear` printed the closed session's cost and the new session's transcript, and left two transcripts.
  - Scrollback keeps the prompts, the one-line turns and the answers as plain text; the steps a live box prunes print once into it as the turn runs, so a long turn's whole path is scrollable too (the ablations: `--plain` for every event as a line, `--no-spill` for none of the pruned steps). Intermediate streamed text is in the transcript. A pipe or `-p` into a file prints every event as a line, as before. `NO_COLOR` turns color off.
  - **Themes** (`crates/dizzi-cli/src/theme.rs`, pure). `--theme NAME`, else `DIZZI_THEME`, picks one: `ink` (the default: high contrast for a dark terminal, one yellow accent), `nightlight` (amber on a dark navy terminal) or `daybreak` (for a light terminal). A theme colors roles (the accent, dim and faint text, ok, error and warning, headings, code spans); other text keeps the terminal's own color, and the background and font stay the terminal's. Colors go out in 24-bit where `COLORTERM` says the terminal takes them, else as the nearest xterm 256 color. A name that is no theme is an error, even with `NO_COLOR`. Every role clears WCAG contrast on the background its theme is for (4.5:1, faint 3:1), which a test checks.
  - Checked in a pty against the real API (2026-12-01): the box drew and redrew in place, a command's output streamed into it, an edit-then-test turn ended `[^_^] … verified`, Ctrl-C during `sleep 30` ended `[x_x] … interrupted`, text typed mid-turn was in the prompt after, and echo was back on after `/exit`.
- **Web search and fetch.** The request offers the API's server-side `web_search_20260209` and `web_fetch_20260209` tools, on the models that have them (Claude Opus 4.6 and later, Sonnet 4.6 and later, Fable). The API runs them, filtering what they return with its own code before it enters the context, and their calls and results come back in the response, so nothing runs on the machine and the sandbox is not involved. Queries and URLs go to Anthropic's servers, as they do from Claude Code.
  - A response that `pause_turn`s in the API's own tool loop is sent back as it is, with no header or message after it, and the API resumes it.
  - Each search shows as `· web_search <query>`, and the cost line counts searches, which are billed apart from tokens and not in its dollars. The context shown in the header and used for naps is the response's last sampling pass: the top-level usage of a response with a tool loop sums every pass.
  - The tool list is fixed for a session, since changing it would drop the session's thinking: the session entry records it, a resume keeps it, and `--resume --no-web` on a session that had the tools is refused. `--no-web` is the ablation.
  - Checked against the real API (2026-11-30): a search answered with its source, a later turn and a resume replayed the search results from the cache, and a fetch read a changelog.
- **Interrupts.** Ctrl-C stops the turn: a model request is dropped at once (it runs on its own thread, and closes its connection at the next event, so the API stops generating), and a running command is killed with everything it started. The model gets the results of the calls that ran, "not run" for the rest, and a note that the human interrupted; a response cut off is discarded, as a broken stream is. The REPL then waits for the next prompt; `-p` exits 130. A second Ctrl-C before the turn has stopped exits at once, and two at the prompt within 2 seconds quit. Each bash command runs in its own process group, so the terminal's Ctrl-C reaches only dizzi, which decides what to kill; the same group kill ends a timed-out command's children.
- **Naps (13.3).** When the last request's context reaches 800k tokens (`--nap-at TOKENS`; `--no-nap` is the ablation), the next request asks for a checkpoint instead: the task, what is finished and how it was checked, what was learned that the code does not say, and the exact next steps. The request goes where the header goes, so it extends the history unchanged and reads it from the cache. Calls made in the checkpoint response are not run. Then the conversation starts over with one message: the checkpoint and the human's request for this turn, followed by a fresh header. The ledger carries over (edits, last check, turn count), and the output gate starts empty, since nothing it would point back to is in view. The transcript marks the nap (`dizzi_nap`), so a resume replays it.
  - Checked against the real API (2026-11-30, a two-bug fix with `--nap-at 1900`): the checkpoint request read 2,345 of its 2,734 tokens from the cache and made no tool calls, the fresh conversation finished the task, and a resume of the napped session read the post-nap conversation from the cache.
  - The fresh conversation writes the system prompt and tools to the cache again, since automatic caching leaves no entry at the end of the system prompt. At real scale that is a few cents per nap.
  - 800k is 80% of the current models' 1M-token window, leaving room for a request's tool results and 64k of output. A model with a smaller window needs a lower `--nap-at`.
- **Cost.** Each turn prints tokens (input, cache reads and writes, output) and an estimate in dollars at list price, for the turn and for the session.

### Not in the tracer bullet

- **A TUI or permission prompts.** The sandbox is the only boundary. There is no threat gate yet (item 4).
- **Subagents, images.**
- **Codex or other providers** (D5).

## MCP

`dizzi run` connects to the MCP servers in `~/.dizzi/mcp.toml` and offers their tools to the model next to its own, named as Claude Code names them, `mcp__<server>__<tool>`, so dizzid records their calls as the same kind of episode. `--no-mcp` is the ablation.

### Onboarding

- `dizzi mcp import` reads every Claude Code and Codex profile in the home directory (`~/.claude*`, `~/.codex*`, `~/.claude.json`, `$CLAUDE_CONFIG_DIR`, `$CODEX_HOME`), or only `--from <dir>`, and adds what it finds to `mcp.toml`. `--dry-run` shows the plan; names limit it to those servers.
  - Claude Code: user-scoped servers (`.claude.json` and `settings.json`), each project's local servers and the project `.mcp.json` servers it approved, both kept to that project (`workspaces`). A local server the project disabled comes in disabled.
  - Codex: `[mcp_servers.*]` in `config.toml`, with its `enabled`, `required`, tool filters, timeouts, bearer token variable and header variables.
  - The same server found in several projects becomes one entry for all of them; one that applies everywhere wins. A different server under a taken name is skipped with both origins named, and a server already in `mcp.toml` is never overwritten.
  - Nothing is dropped silently: a server dizzi cannot run (the old HTTP+SSE transport, a header helper command) is listed with the reason, and every setting not carried over is named.
- `dizzi mcp list` shows the servers; header and env values are never printed. `dizzi mcp check [names]` connects and lists each server's tools with what their definitions cost per request, and exits 1 if one failed. `dizzi mcp login <name>` signs in through the browser; `logout` forgets it.
- `mcp.toml` takes, per server: `command`, `args`, `env`, `cwd` (stdio) or `url`, `headers`, `env_headers`, `bearer_token_env_var`, `oauth` (`client_id`, `callback_port`, `scopes`) (HTTP); and `enabled`, `required`, `workspaces`, `enabled_tools`, `disabled_tools`, `startup_timeout_secs` (30), `tool_timeout_secs` (120). Text fields take `${VAR}` and `${VAR:-default}`; an unset variable without a default fails that server, never sends an empty value.

### The protocol

- **Two eras.** MCP 2026-07-28 dropped the `initialize` handshake: every request carries its version and capabilities in `_meta`, and servers answer `server/discover`. dizzi probes `server/discover` first and falls back to `initialize` (offering 2025-11-25) when the probe fails the way an older server fails: a JSON-RPC error, an HTTP 400, 404 or 405 without a current-era error code, or a stdio server that exits on it (started again for the handshake). A 401 is never taken for an older server.
- **Transports.** Stdio: dizzi's environment minus its API keys, plus `env`, in the server's own process group, stderr appended to `~/.dizzi/mcp-logs/<server>.log`. A server's `ping` is answered; anything else it asks is refused, since dizzi offers no sampling, roots or elicitation. Streamable HTTP: JSON or event-stream responses, `Mcp-Method`, `Mcp-Name` and `x-mcp-header` parameters in the current era, `Mcp-Session-Id` and the negotiated `MCP-Protocol-Version` in the older one.
- **Results** become text. Images, audio and binary resources are named, not shown; a result asking for more input (`input_required`) is an error, since dizzi cannot answer it yet. A result is cut to 30,000 characters from the start.
- **Interrupts.** Ctrl-C ends a running call at once (on stdio, the server is sent `notifications/cancelled`).

### OAuth

`dizzi mcp login` follows MCP's authorization spec: the authorization server comes from the 401's `resource_metadata` or the well-known URLs, in the spec's order; protected resource metadata for another resource is refused; an authorization server without PKCE S256 is refused. dizzi registers itself as a public native client (or uses a configured `client_id`), listens on a loopback port, and sends `resource` with both requests; the callback's `state` and `iss` are checked before the code is used. Tokens are kept in `~/.dizzi/mcp-<server>-key` (0600), with the issuer and URL they are for, and refreshed a minute before they expire or once after a 401.

### Safety

- MCP tools run outside the bash sandbox and act on the servers' own systems; the system prompt says so. Which servers to trust is the human's call, made in `mcp.toml`.
- `mcp.toml` can hold tokens copied from other configs, so it is written 0600 and the sandbox denies reading it, as it does `~/.dizzi/*-key`.

### Fixed for a session

The tool list is part of every request, and changing it would drop the session's thinking, so a session's MCP tools are fixed when it starts and recorded in its `dizzi_session` entry. A resume offers exactly those, connecting their servers again; a server that is gone or fails makes its calls fail with the reason. `--resume --no-mcp` on a session that had MCP tools is refused. A server that fails to start is left out and named on the startup line (`mcp: deepwiki (3 tools) · atlassian FAILED: needs a login: dizzi mcp login atlassian`); one marked `required` stops `dizzi run` instead.

### What was checked live (2026-12-02)

- `dizzi mcp import` over the human's Claude Code and Codex profiles: 12 servers, user and local scopes joined, one name clash reported. `dizzi mcp check`: current-era and handshake-era servers over HTTP and stdio connected; OAuth servers said they need a login; a server with a rejected API key did too.
- `dizzi run --model ollama:qwen3:4b` called a public server's tool (`mcp__deepwiki__read_wiki_structure`) and answered from it; the session resumed with the same tools, and `--resume --no-mcp` was refused.
- Not yet checked live: a browser sign-in against a real authorization server (the flow is tested end to end against a local one).

## Cost

`dizzi run` uses an Anthropic API key (`ANTHROPIC_API_KEY`, or the one the setup guide saved) and is billed per token. It cannot run on a Claude subscription the way Claude Code does. It can run on a ChatGPT plan: sign in from `dizzi providers` (ChatGPT plan) and pick a `chatgpt:` model, which the cost line shows as "ChatGPT plan" (docs/subscriptions.md). At list price, Claude Opus 5.5 is $4 per million input tokens, $20 per million output and $0.20 per million cache reads. A coding turn is mostly cached history, so the cost line's cache-read count is the number to watch.

## How it is judged

The tracer bullet stays if, on real tasks the human brings, it can work through a whole task. It's run side by side with Claude Code on the same task, and three things are compared:
- whether the task got done
- how many corrections the human had to make (the correction heuristic from memory.md section 6)
- the cost per finished task

`dizzi eval harness [--days 30]` reads the human's own sessions and prints, per workspace where both ran, each harness's sessions, prompts, corrected follow-up prompts, interrupts and cost, then the pooled correction difference with its interval and the cost per prompt. It needs no daemon. Whether each task got done is not in the transcripts and stays the human's call; the ablation runner ([bench.md](bench.md)) covers well-specified tasks.

- **Which sessions:** every `dizzi run` session, and interactive Claude Code sessions only (entrypoint `cli`) from every profile in the home directory: `-p` runs and the sessions dizzid starts for sleep and review are not the human working.
- **Corrections:** the wording heuristic on each prompt after a session's first (memory.md section 6), as in the review and memory reports.
- **Cost:** list price. For Claude Code, its own `cost-state` record, which covers requests its transcript never shows (in one session checked, about 5% more than the transcript's usage); for `dizzi run`, its transcript's usage, which records every request. Hour-long cache writes are priced at 2x input. Web searches are not included.

## 5. The workspace header (1.1, 1.4, 12.3)

Decided 2026-11-25: the header is added **without pruning**. Old tool output stays in the history, so the header does not shrink context; it tests one question, whether a compact, fresh statement of the session's state keeps the model on track. Dropping old tool results (a nap, 13.3) was set aside: it would cost the prompt cache and the earlier thinking on every nap. Naps were added on 2026-11-30 only where the context would otherwise run out (section "The loop"), so that cost is paid once, near the window, instead of never finishing.

### What it says

Rendered fresh before every model request from what the loop observed, never accumulated, and hard-capped at 1500 characters (1.4); long items are cut, never allowed to grow it. When the lines together run over, the prose lines give first (`edited this session`, `session began with`, `goal`, `numbers`, each keeping at least 60 characters), so the state lines the model has nowhere else (`last check`, `evidence`, `git`, `sandbox`, `background`) stay whole.

| Line | From |
|---|---|
| `goal` | The current turn's human prompt. A review's wake keeps the human's goal and adds `now: answering a second model's review`. |
| `session began with` | The session's first prompt, from the second turn on. |
| `turn · request · context` | The turn and request count, and the last request's input size (input plus cache reads and writes): the session's fatigue. |
| `edited this session` | Files changed through `write_file` and `edit_file`, newest first, 8 shown. |
| `last check` | The last check command (a test, build, lint or type check, by the evidence gate's classifier), how it ended and how many requests ago. A piped check is judged by its output, as the gate does; if the output says neither, it is `unclear`. |
| `evidence` | Whether the last code edit is covered by a passing check after it. Prose edits do not count, as in the gate. |
| `numbers` | Up to three latest metric claims from final assistant text, newest first. Write `metric: <name> <value>` on its own line to set or replace one, or `metric: <name> -` to clear it. |
| `git`, `sandbox` | Body state (12.3): branch and ahead/behind, the prior branch after a branch change, in-progress rebase/merge/cherry-pick state, changed and untracked counts, the first changed tracked file with a count of the rest and whether the tracked changes are staged, unstaged or mixed (`3 changed (focus.rs +2, unstaged)`), or why git could not say; the sandbox mode. |
| `background` | Processes still in the command's process group after a normal shell exit, rechecked before each request with one `ps` query while tracked jobs are alive; an exited process is shown once. |

When bash directly runs an artifact under `target/debug` or `target/release`, dizzi compares its mtime with the source files already reported by the header's git status read.
If the artifact predates any of them, the model's tool result ends with a short note naming up to three files.
The note is added after the gate, so dizzid, the evidence gate and the header still see the raw command output.
`cargo run` is not checked because the binary it selects is implicit.
The existing `--no-header` ablation also disables this check because it supplies the changed-file list.

Bash timeouts say that this tool call's limit was reached and the process group was killed, distinct from a human interrupt or a command exit.
After a normal return, dizzi checks the command's process group outside the shell and records surviving PIDs in the tool result and transcript.
Before each request, one `ps -o pid= -p ...` call checks recorded PIDs while any are believed alive.
PID reuse can make an exited process appear alive.
If process inspection fails, the header says so instead of guessing.
The header line is covered by `dizzi run --no-header`.

### How it is sent

- **A turn-scoped system message.** The header is `{"role": "system", "clear_at": "next_user_message", "content": ...}` after the last user message (beta `mid-conversation-system-clear-at-2026-08-21`). The model sees only the newest copy. Earlier copies stay in the history byte for byte, so it stays append-only, the cache keeps matching and earlier thinking stays valid; a cleared copy costs no input tokens.
- **Models without it** (Claude Sonnet 5 and older) get the header as a text block at the end of the user message instead. Those copies do render and cost tokens, which is the documented fallback.
- **A failed request.** A system message cannot be followed by a user message, so a header whose request failed is removed before the next prompt. No response was made with it in view, so nothing depends on it.
- **The transcript** records each header as a `system` entry (`subtype: dizzi_header`), which no reader takes for a prompt.
- **Ablation:** `dizzi run --no-header`.
- In `dizzi run`, the model is told to add a `metric:` line for changing numbers. Claims are session-scoped and retained in the transcript ledger on resume.

### How it is judged

With the rest of the tracer bullet (section "How it is judged"): on real tasks, the same task with and without `--no-header`, comparing completion, corrections and cost. The header's own cost is small by construction, since only one copy renders per request.

### Not yet

- dizzid's state in the header: open predictions, due intentions, active memories. dizzid still adds those as text after tool results.
- Hypotheses and parent intent beyond the session's first prompt (1.1), which need the model to state them.

## 6. The output gate (8.2, 8.3)

Tool output is the bulk of a coding session's context: a test suite rerun after a one-line fix repeats thousands of lines the model has already read. The gate decides what of each output enters the conversation.

**Why it is safe here.** The history is never pruned (section 5), so anything the model was shown earlier is still above in the conversation. The gate only ever folds what the model has already seen, and says where it is.

### The rules

| Rule | When | What enters |
|---|---|---|
| Repeat read | `read_file` of the same file and range whose content is unchanged since an earlier read this session | A pointer: unchanged since the read N requests ago, still above. |
| Repeat run | `bash` with the same command as an earlier call | The lines that are new since that run, with runs of unchanged lines folded to a count, and always its last 3 lines (the summary and `[exit N]`). If nothing is new, it says the output is the same, with the last lines. |
| Repeat output | Successful `bash` output over 1,000 characters whose cleaned content matches a recent successful output from a different command | A reference to the earlier command, plus the first and last 3 lines. Failed calls are never collapsed by this rule. |
| Repeated failure | A normalized `bash` command shape failed earlier in the same human turn with the same exit code, timeout, or interrupt | One line before the result says how many times that shape has failed and the failure class. The result body is unchanged. |
| Flood | Any `bash` output with 5 or more consecutive lines that differ only in numbers (progress, chunk counters, parameterized test names) | The first two and last line of each run, with a count. |
| JSON shape | A successful `bash` output of at least 4,000 characters that parses as JSON with an array of at least 4 objects sharing one key set, or as JSON-lines whose rows all share one key set | The first object of each such array plus a count marker; JSON-lines keep the first row plus a count. Top-level scalar fields remain. The note says the other values are not shown. |

- **What counts as unchanged in a rerun.** Lines are compared with what changes on every run masked: durations, long numbers (timestamps, pids), hex ids (build hashes), temporary directory names and UUIDs. Small numbers stay meaningful, so a changed count or line number is news. Lines are matched as a multiset, so interleaved parallel output still matches.
- **Terminal control** (ANSI escapes, `\r` redraws) is stripped from `bash` output.
- **Repeat output memory** keeps fingerprints for at most 32 large successful outputs, with a short command label, request number and character count. The bash tool merges stderr into stdout, so a failed call passes whole and is never fingerprinted.
- **The JSON fold is the one rule that hides values the model has not seen.** Entries with the same keys can still differ in value (one failed trial among 900), so the note says so and points to `jq` or `full_output: true`. Nonzero exits and tool errors are never folded. `read_file` output is numbered lines, not JSON, so the rule does not apply to it; a fold skips the flood scan, which is what keeps a 400KB document under a millisecond.
- **Never worth a note.** A gated version must save at least 200 characters, or the raw output passes.
- **Every gated output says how to see all of it:** `full_output: true` on the call, a field on `read_file` and `bash`.
- **Only the model's copy changes.** dizzid's episodes, the evidence gate, predictions and the workspace header see the raw output.
- **Failure nudges are turn-scoped.** A successful file edit resets the exit-code counts (a rerun after an edit is iteration), but not timeouts, which edits do not change. Exit 1 from programs that answer by exit status (`grep`, `rg`, `diff`, `test` and the like) is not a failure. Nudges apply with `full_output: true`, and `--no-gating` disables them with the rest of the output gate.
- **Recorded:** each gated call is a `system` entry in the transcript (`subtype: dizzi_gated`, with the rule and raw and admitted sizes). After a turn the CLI prints the session's admitted share: `[tool output: X of Y chars admitted (Z% held back), N calls gated]`.
- **Ablation:** `dizzi run --no-gating`.

### What it did on real output

Two runs of this repo's `cargo test --workspace` with nothing changed between them (43,233 characters each, 2026-11-25): the second entered as 3,830 characters, 91% held back. What remained was the lines that really differ between runs: per-run random ids and lines interleaved differently by parallel tests. Its summary and exit status were kept.

### Metric and kill criterion

**Metric (8):** tool output admitted per task, from the transcript's `dizzi_gated` entries, against the same tasks under `--no-gating`. The gate is kept only if the gated runs do not need more requests or more corrections to finish: folding that makes the model reread with `full_output` more often than it saves is a loss.

### Not yet

- **Stack traces collapsed to novel frames** (8.3).
- **A salience router** (8.1) deciding which output interrupts.

