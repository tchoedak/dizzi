# Noesis's own agent loop (Phase 2, tracer bullet)

Status: **tracer bullet built 2026-11-24**: `noesis run`. Next: the workspace header (section 5).
Decision: [D3](decisions.md#d3-phasing-host-inside-existing-harnesses-first---accepted) was amended on 2026-11-24 to start Phase 2 now, as a tracer bullet judged on real tasks. Before, it waited for Phase 1 data.

## Why now

D3 said to build Phase 2 once Phase 1 metrics justified it and the host became the limit. Two things changed the call:
- **Phase 1 data comes slowly.** noesisd sees about 1 or 2 of the human's sessions a day, so the A/B comparisons for items 2, 5 and 6 will take months.
- **The host is already the limit for the ideas Phase 2 exists for.** [Spike O5](spikes/o5-hook-surface.md) found that hooks cannot do these:
  - render a workspace header instead of an accumulating transcript (1.1)
  - gate or rewrite tool output (8.2, 8.3)
  - replace compaction with naps (13.3)

A tracer bullet tests the Phase 2 bet directly: is noesis's own loop good enough for real work, and do its mechanisms help? It does that by running real tasks side by side with Claude Code.

## What it is

`noesis run` in a repo starts a plain line REPL. `noesis run -p "<prompt>"` runs one prompt and exits.

| Part | Path | What it does |
|---|---|---|
| ModelAdapter | `crates/noesis-loop/src/api.rs` | The Messages API over raw HTTP, since Rust has no official SDK. API version `2026-10-21`. Retries 408, 409, 429 and 5xx, and connection errors, honoring `retry-after`. Accounts tokens and cost. |
| Tools | `crates/noesis-loop/src/tools.rs` | `read_file`, `write_file`, `edit_file` (one exact match) and `bash`. Each has a strict schema. File tools stay inside the workspace, symlinks included. |
| Sandbox | same | `bash` runs under Seatbelt (`sandbox-exec`): writes are allowed only in the workspace, temporary directories and tool caches. Off macOS it refuses to run without `--no-sandbox`. |
| TranscriptSink | `crates/noesis-loop/src/transcript.rs` | `~/.noesis/sessions/<session>.jsonl`, mode 0600, in Claude Code's shape, so noesisd's readers (predictions, prompts, sleep, the reports) work unchanged. Injected text is `isMeta`. Each response is recorded with the model that answered, its stop reason and its usage, so a report can price a session. |
| Harness | `crates/noesis-loop/src/harness.rs` | noesisd over the same RPCs the hooks send. |
| AgentLoop | `crates/noesis-loop/src/agent.rs` | The turn loop. |
| REPL | `crates/noesis-cli/src/run.rs` | Input, background review, cost lines. |

### The loop

- **The request.** Default model `claude-opus-5-5` with adaptive thinking and effort `high`, `max_tokens` 16000, non-streaming. Prompt caching is automatic (`cache_control` on the request). `fallbacks: "default"` is set for the models that support it, so a policy decline is retried on a fallback model chosen by category.
- **History is append-only.** The model's content goes back exactly as it came, thinking blocks included. That's what preserved thinking requires.
- **`tool_use`.** The loop runs each call, then sends back all results in one user message. Context noesisd adds after a call (a surprise, a memory, an intention) follows them as text.
- **`max_tokens` with a call in it.** The calls are not run; each gets an error result asking the model to retry in smaller steps.
- **`refusal`.** The turn ends with nothing run. The unanswered calls get "not run" results before the next prompt.
- **End of turn.** The loop asks noesisd's gate whether the turn may stop.
  - A block comes back to the model as "Stop hook feedback", and the next stop carries `stop_hook_active`, as in Claude Code.
  - After the turn, it goes to `review.turn` in the background. Findings start a continuation with `stop_hook_active`, and that turn also goes to review, which is how noesisd links it as the fix turn.
- **Cost.** Each turn prints tokens (input, cache reads and writes, output) and an estimate in dollars at list price, for the turn and for the session.

### Not in the tracer bullet

- **Streaming:** output appears only when each response is complete.
- **A TUI, interrupts or permission prompts.** The sandbox is the only boundary. There is no threat gate yet (item 4).
- **MCP, subagents, web tools, images.**
- **Resume.** Each `noesis run` is a new session.
- **Codex or other providers** (D5).

## Cost

`noesis run` uses `ANTHROPIC_API_KEY` and is billed per token. It cannot run on a Claude subscription the way Claude Code does. At list price, Claude Opus 5.5 is $4 per million input tokens, $20 per million output and $0.20 per million cache reads. A coding turn is mostly cached history, so the cost line's cache-read count is the number to watch.

## How it is judged

The tracer bullet stays if, on real tasks the human brings, it can work through a whole task. It's run side by side with Claude Code on the same task, and three things are compared:
- whether the task got done
- how many corrections the human had to make (the correction heuristic from memory.md section 6)
- the cost per finished task

This is recorded per task by hand to start with; an eval runner (D9) comes once there are enough tasks.

## 5. Next: the workspace header (1.1)

The first mechanism only an own loop can have: each request carries a compact header rendered from the session's state, rather than letting old tool output pile up in the history. The design comes next. Preserved thinking requires the history to stay append-only, so the header has to come as a mid-conversation system message, not as an edit to earlier turns.
