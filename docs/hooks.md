# Dizzi inside Claude Code and Codex

Dizzi's mechanisms also run inside existing harnesses, through their hooks, with `dizzid` doing the work. `dizzi run`, dizzi's own agent, gets all of this without any wiring.

Install dizzi:

```sh
curl -LsSf https://github.com/tchoedak/dizzi/releases/latest/download/dizzi-installer.sh | sh
```

The first hook or command that needs dizzid starts it (`dizzi daemon`, logging to `~/.dizzi/dizzid.log`); `dizzi status` shows whether it runs and what its configuration leaves off. `DIZZI_AUTOSTART=off` turns that off, and then you start it yourself with `dizzi daemon &`. After an upgrade, the first hook or command finds the dizzid from the older release still running, stops it and starts its own, noting `replacing dizzid <old> (pid <n>) with <new>` in the log; a newer or unrecognized version is left alone. `DIZZI_DAEMON_REPLACE=off` keeps the old one.

## The feedback loop

Wire the hook into Claude Code (`settings.json`):

```json
{"hooks": {"UserPromptSubmit": [{"hooks": [{"type": "command", "command": "dizzi hook prompt-submit"}]}]}}
```

Then, in any session, type `fb: <what was wrong>` (or `fb:^3 ...` to point three turns back). The note is recorded without reaching the model. A fixer agent works on it in `~/.dizzi/worktrees/<id>` on a `feedback/<id>-<slug>` branch, pushes it, and opens a draft PR. Track it with `dizzi fb list` and `dizzi fb show <id>`.

Configuration lives in `~/.dizzi/config.toml`; see [feedback-loop.md](feedback-loop.md#configuration).

## The prediction loop, review, intentions and memory

Add these hooks next to the one above:

```json
{"hooks": {
  "SessionStart": [{"hooks": [{"type": "command", "command": "dizzi hook session-start"}]}],
  "PostToolUse": [{"matcher": "*", "hooks": [{"type": "command", "command": "dizzi hook post-tool"}]}],
  "PostToolUseFailure": [{"matcher": "*", "hooks": [{"type": "command", "command": "dizzi hook post-tool"}]}],
  "Stop": [{"hooks": [
    {"type": "command", "command": "dizzi hook stop"},
    {"type": "command", "command": "dizzi hook review", "asyncRewake": true, "timeout": 600}
  ]}]
}}
```

For Codex, put the `SessionStart`, `PostToolUse` and `Stop` entries in `$CODEX_HOME/hooks.json` (no `PostToolUseFailure`, which Codex never fires, and no `dizzi hook review`, which needs Claude Code's `asyncRewake`), then start `codex` once and trust them when it asks.

Every tool call becomes an episode (`dizzi episodes`). The model is asked to write `predict: ...` before consequential commands and is told when it was wrong. A turn that edited code cannot end until a check or run succeeds after the last edit, or the model says the change is unverified. Measure the rate on your own past sessions with `dizzi eval false-done`. Design and baseline: [prediction-loop.md](prediction-loop.md).

When a turn that edited code ends with its checks passing, a second model (a read-only run of Codex by default, see [Background agents](#background-agents)) reviews what it changed, in the background, so you never wait. If it finds a likely bug, the session wakes with the findings, and the agent checks them, fixes the real ones and says which it rejected. Half of eligible turns are withheld, and reviewed only in shadow, so `dizzi eval review` can show whether review reduces the corrections you have to make. Design: [review.md](review.md).

Work left for later is not left to chance. The agent is asked to write `later: <action>` (or `later on 2026-12-03: ...`, or `later at path:docs/*.md: ...`) when it defers something, and the next session in that repo, or the first one on that date, or the first tool call that touches that place, is shown the intention with its id. It closes it with `done: <id>` or `drop: <id> <why>`. `dizzi later add` / `list` / `done` / `drop` do the same by hand. A random 30% of agent-written intentions are withheld, and once a day, when idle, a read-only judge checks the repo to decide whether each fired intention was done, on both arms alike, so `dizzi eval intentions` can show whether reminders get work done. Design: [intentions.md](intentions.md).

Memories attach to places in a repo, not to the session start: `dizzi memory add --place 'path:src/db/*.rs' "..."` surfaces the note when an agent reads, edits or runs something there, once per session, re-checked first if it has a verifier. A random 30% is withheld so the effect can be measured. When the machine has been idle for 30 minutes, at most once a day, dizzid "sleeps": it digests recent sessions (your corrections, wrong predictions, fail-then-fix loops, gate blocks, `fb:` notes), asks a read-only agent run for memories, keeps only those that pass its checks, and sends the diff to agent-inbox. `dizzi sleep --dry-run` shows what it would do. Design: [memory.md](memory.md).

## Background agents

The `fb:` fixer, review, sleep and the intentions judge each run a headless agent. Each setting (`[fixer]`, `[review.reviewer]`, `[memory.sleeper]`, `[intentions.judge_agent]` in `~/.dizzi/config.toml`) takes a `kind`:

- `auto` (the default): Codex if `codex` is on PATH, else Claude Code if `claude` is, else dizzi's own agent. dizzid picks once when it starts, and its log and `dizzi status` say when it picked anything but Codex.
- `codex`, `claude`: that CLI, with an optional `model`.
- `dizzi`: dizzi's own agent, `dizzi run -p`, with an optional `model` (`provider:model`). It needs only a model provider (`dizzi providers`), no other agent. Review, sleep and the judge run it `--read-only` (no write tools and no MCP; on macOS shell commands write only temporary directories, elsewhere there is no shell and a read-only `git` tool reads instead) and `--ephemeral` (no transcript kept, last-used model untouched), with the answer written by `--output`.
- `command`: any program, with `argv`.

Off macOS there is no bash sandbox, so a `dizzi` fixer runs its commands unconfined (`--no-sandbox`), where Codex's fixer runs in its own workspace-write sandbox.
