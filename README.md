# Noesis

A coding agent harness modeled on how human minds plan, remember, react and anticipate.

Published as **noesis-agent**; the binaries are `noesis` and `noesisd`.

> **Status: early.** Build items 0 (feedback loop) and 1 (prediction loop and evidence gate) work on top of Claude Code, and item 2 (place-indexed memory) works on Claude Code and Codex: memories added by hand or formed by sleep. Start with [docs/inspiration.md](docs/inspiration.md).

## Why

Today's coding agent harnesses are mostly one large context window plus a memory file loaded at session start.
The brain works the other way around: a tiny conscious workspace surrounded by specialized systems that predict, filter, gate, interrupt, consolidate and delegate.

Noesis moves cognition out of the context window and into those systems:

- **Predict, then observe.** Every consequential action carries a prediction; mismatch drives attention, learning and stopping. "Done" requires observed evidence.
- **Sleep.** An offline job replays sessions, consolidates what matters, and prunes what doesn't.
- **Memory with a place.** Memories attach to files, symbols and commands, surface only when relevant, and carry verifiers so they never go silently stale.
- **Intentions with triggers.** "When X happens, do Y" is held by the harness, not by the model's recall.
- **Calibrated fear.** Fast deterministic vetoes, premortems for risky plans, and caution learned from past incidents that fades with repeated safe outcomes.
- **Habits.** Routine sequences compile into zero-token scripts.
- **Two hands.** One model holds the frame (spec, tests, review) while another does the fine work.

Every mechanism is a hypothesis behind an ablation flag. It stays only if it measurably helps.

## Try the feedback loop

Build item 0 works today on top of Claude Code.

```sh
cargo install --path crates/noesis-cli --locked   # the `noesis` binary
cargo install --path crates/noesisd --locked      # the daemon
noesisd &                                          # or run it under launchd
noesis status
```

Wire the hook into Claude Code (`settings.json`):

```json
{"hooks": {"UserPromptSubmit": [{"hooks": [{"type": "command", "command": "noesis hook prompt-submit"}]}]}}
```

Then, in any session, type `fb: <what was wrong>` (or `fb:^3 ...` to point three turns back). The note is recorded without reaching the model. A fixer agent works on it in `~/.noesis/worktrees/<id>` on a `feedback/<id>-<slug>` branch, pushes it, and opens a draft PR. Track it with `noesis fb list` and `noesis fb show <id>`.

Configuration lives in `~/.noesis/config.toml`; see [feedback-loop.md](docs/feedback-loop.md#configuration).

## Try the prediction loop

Add these hooks next to the one above:

```json
{"hooks": {
  "SessionStart": [{"hooks": [{"type": "command", "command": "noesis hook session-start"}]}],
  "PostToolUse": [{"matcher": "*", "hooks": [{"type": "command", "command": "noesis hook post-tool"}]}],
  "PostToolUseFailure": [{"matcher": "*", "hooks": [{"type": "command", "command": "noesis hook post-tool"}]}],
  "Stop": [{"hooks": [
    {"type": "command", "command": "noesis hook stop"},
    {"type": "command", "command": "noesis hook review", "asyncRewake": true, "timeout": 600}
  ]}]
}}
```

For Codex, put the `SessionStart`, `PostToolUse` and `Stop` entries in `$CODEX_HOME/hooks.json` (no `PostToolUseFailure`, which Codex never fires, and no `noesis hook review`, which needs Claude Code's `asyncRewake`), then start `codex` once and trust them when it asks.

Every tool call becomes an episode (`noesis episodes`). The model is asked to write `predict: ...` before consequential commands and is told when it was wrong. A turn that edited code cannot end until a check or run succeeds after the last edit, or the model says the change is unverified. Measure the rate on your own past sessions with `noesis eval false-done`. Design and baseline: [prediction-loop.md](docs/prediction-loop.md).

When a turn that edited code ends with its checks passing, a second model (a read-only Codex run by default) reviews what it changed, in the background, so you never wait. If it finds a likely bug, the session wakes with the findings, and the agent checks them, fixes the real ones and says which it rejected. Half of eligible turns are withheld, and reviewed only in shadow, so `noesis eval review` can show whether review reduces the corrections you have to make. Design: [review.md](docs/review.md).

Work left for later is not left to chance. The agent is asked to write `later: <action>` (or `later on 2026-12-03: ...`, or `later at path:docs/*.md: ...`) when it defers something, and the next session in that repo, or the first one on that date, or the first tool call that touches that place, is shown the intention with its id. It closes it with `done: <id>` or `drop: <id> <why>`. `noesis later add` / `list` / `done` / `drop` do the same by hand. A random 30% of agent-written intentions are withheld, and once a day, when idle, a read-only judge checks the repo to decide whether each fired intention was done, on both arms alike, so `noesis eval intentions` can show whether reminders get work done. Design: [intentions.md](docs/intentions.md).

Memories attach to places in a repo, not to the session start: `noesis memory add --place 'path:src/db/*.rs' "..."` surfaces the note when an agent reads, edits or runs something there, once per session, re-checked first if it has a verifier. A random 30% is withheld so the effect can be measured. When the machine has been idle for 30 minutes, at most once a day, noesisd "sleeps": it digests recent sessions (your corrections, wrong predictions, fail-then-fix loops, gate blocks, `fb:` notes), asks a read-only Codex run for memories, keeps only those that pass its checks, and sends the diff to agent-inbox. `noesis sleep --dry-run` shows what it would do. Design: [memory.md](docs/memory.md).

## Noesis's own loop (Phase 2 tracer bullet)

`noesis run` in a repo starts noesis's own agent: a plain REPL (`noesis run -p "..."` for one prompt). It's Claude Opus 5.5 over the Messages API, with read, write, edit and a sandboxed `bash`, and every mechanism above works the same way through noesisd. It is billed per token through `ANTHROPIC_API_KEY`, not a subscription, and prints the cost of each turn. Design and limits: [agent-loop.md](docs/agent-loop.md).

`noesis bench` measures it: `mine` turns a repository's history into tasks (a past commit's tests put back, the code reset), `run` gives each task to `noesis run` with and without each mechanism and to Claude Code, and `report` compares solve rate, cost, requests and tool output. Design and what it can and cannot decide: [bench.md](docs/bench.md).

## Docs

- [Inspiration](docs/inspiration.md) - the ideas, numbered, with the science behind each and the metric that decides it.
- [System decisions](docs/decisions.md) - language, process shape, storage, phasing.
- [Feedback loop](docs/feedback-loop.md), [prediction loop](docs/prediction-loop.md), [memory](docs/memory.md) and [review](docs/review.md) and [intentions](docs/intentions.md) - designs for build items 0, 1, 2, 5 and 6.
- [Architecture diagram](.vizeng/system.json) - editable with vizeng; text view in [system.model.md](.vizeng/system.model.md).
- [Internal design](.vizeng/internals.json) - one card per abstraction (role, contract, effects, failures); text view in [internals.model.md](.vizeng/internals.model.md).

## Roadmap

0. Feedback loop: annotate harness behavior, and a fixer agent improves Noesis on a branch ([design](docs/feedback-loop.md))
1. Prediction-error loop and evidence-gated done
2. Place-indexed memory with sleep consolidation
3. Habit compilation
4. Threat appraisal and learned caution
5. Asymmetric model pair: a second model reviews each turn that edited code ([design](docs/review.md))
6. Intentions: reminders bound to the next session, a date or a place ([design](docs/intentions.md))

Phase 1 runs inside existing harnesses via hooks; Phase 2 is Noesis's own agent loop. See [decisions D3](docs/decisions.md#d3-phasing-host-inside-existing-harnesses-first---proposed).

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

[Apache-2.0](LICENSE)
