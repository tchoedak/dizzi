# Spike O5: what the host hook surfaces can carry

Date: 2026-11-17. Hosts: Claude Code (`claude -p`, Opus 5.5) and codex-cli 0.162.1.
Resolves open item O5 in [decisions.md](../decisions.md) for build item 1 (inspiration 2.1-2.6).

## Method

A logging hook was attached to `PreToolUse`, `PostToolUse`, `PostToolUseFailure`, `Stop` and `SubagentStop` through `--settings`.
It ran in a throwaway git repo with a one-line bug (`add` returning `a - b`) and a pytest test, in two real `claude -p` sessions:

1. Run a failing `ls`, fix the bug, "do not run tests unless asked". The `Stop` hook blocks the first stop, and `PreToolUse` injects a marker string as context.
2. Write a `predict:` line before each Bash command, run the tests, fix, rerun. `PostToolUse` injects a marker, and every hook snapshots the transcript tail at the moment it fires.

## Findings: Claude Code

| Question | Answer |
|---|---|
| Does a hook see each tool call? | Yes. `PreToolUse` and `PostToolUse` get `tool_name`, `tool_input`, `tool_use_id` (the join key), `prompt_id`, `session_id`, `transcript_path` and `cwd`. Post also gets `tool_response` and `duration_ms`. |
| Exit status of Bash? | There is no exit code field. Success fires `PostToolUse`, with `tool_response.{stdout, stderr, interrupted}`. A non-zero exit fires **`PostToolUseFailure`** instead, with `error: "Exit code N\n<output>"` and `is_interrupt`. Both must be hooked. |
| Is the input stable between Pre and Post? | **No.** Another `PreToolUse` hook (here, the user's `rtk` command rewriter) changed `python3 -m pytest -q` into `rtk pytest -q`. Pre saw the original, Post saw the rewritten command, and the output was compressed (`Pytest: 1 passed`). Classify commands on both forms, joined by `tool_use_id`. |
| Can a hook feed text to the model? | Yes, both ways. `hookSpecificOutput.additionalContext` from `PreToolUse` and from `PostToolUse` / `PostToolUseFailure` reached the model: it quoted the markers back verbatim. |
| Can `Stop` force more work? | Yes. `{"decision":"block","reason":...}` made the model continue: it ran the tests and reported. The next `Stop` arrived with `stop_hook_active: true`, the built-in loop guard. `Stop` also carries `last_assistant_message`, the claim being made. |
| Can the hook read the model's prediction text? | **Not reliably at `PreToolUse`.** In run 2 the first `PreToolUse` saw the `predict:` text and its `tool_use` in the transcript, but the second did not: the entry had not been flushed yet. By `PostToolUse` both were present. Read predictions at Post time, joined by `tool_use_id`, with a short bounded retry. |
| Cost of the gate | One extra model turn when it fires. Run 1: 6 turns, $0.32. |

**A behavior to design for:** the gate's reason overrode the user's explicit "do not run tests". The model treated the hook as the ask.
A gate that only says "run the tests" fights legitimate user intent.

## Findings: Codex

codex-cli 0.162.1 has a stable `hooks` feature.
`~/.codex/hooks.json` and `config.toml` use the same event names: `PreToolUse`, `PostToolUse`, `PermissionRequest`, `UserPromptSubmit`, `SessionStart`, `Stop`, `SubagentStop`, `PreCompact`.

**Exercised 2026-11-18** with `codex exec` in a scratch project, capture hooks in its `.codex/hooks.json`, and `--dangerously-bypass-hook-trust` (for those hooks only):

| Question | Codex behavior |
|---|---|
| Turn key | `turn_id` on `PostToolUse` and `Stop`; no `prompt_id` |
| Edits | tool `apply_patch`; the patch text is in `tool_input.command` (`*** Update File: path`) |
| Shell output | `tool_response` is a plain string |
| Failing command | still fires `PostToolUse`; **no exit code and no `PostToolUseFailure`** |
| Where the exit code is | the rollout (`transcript_path`): an `item_completed` event whose `item.id` is the hook's `tool_use_id`, with `status` (`completed`/`failed`) and `exit_code` |
| Assistant text | rollout `response_item` messages with `output_text` blocks, before the tool's `item_completed` |
| `SessionStart` / `PostToolUse` `additionalContext` | reaches the model (as a developer message) |
| `Stop` `{"decision":"block","reason"}` | the model continues; the next `Stop` has `stop_hook_active: true` |
| Trust | new or changed hooks do not run until trusted: the TUI asks at startup ("Hooks need review"), or `/hooks` |

`codex exec` blocks on an open stdin; run it with `< /dev/null`.

## What this means for D3 Phase 1

- **Supported now in Claude Code:**
  - 2.1 predictions: model-written `predict:` lines, read at Post
  - 2.2 structured diffing: exit status and test counts from Post/Failure
  - 2.3 surprise -> attention: context injected after a mismatch
  - 2.5 repeated surprise: context, or a `PreToolUse` deny on edits
  - 2.6 evidence-gated done: `Stop` block
- **Not supported by hooks:** rewriting tool output before the model sees it.
  - Post `additionalContext` adds text; it does not replace the output.
  - This confirms the expected Phase 2 limit for 8.2 and 8.3.
- **Codex:** supported through a small adapter (turn key, string output, result from the rollout). See the table above.

## Not checked

- How a `Stop` block message renders in the interactive TUI. Only `-p` was used.
- The `MultiEdit` and `NotebookEdit` payloads.
- Hook latency under load. Each hook is a process spawn, measured only informally (sessions did not feel slower).
