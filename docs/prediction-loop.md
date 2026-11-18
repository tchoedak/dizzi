# Prediction loop and evidence-gated done (build item 1)

Status: **Built.** Ideas: [inspiration 2.1-2.6](inspiration.md#2-prediction-error-drives-the-core-loop).
Grounded in [spike O5](spikes/o5-hook-surface.md). Runs in Phase 1 (D3) through Claude Code hooks.

**Deciding metric:** the false-done rate. A false-done is a turn that ends after code edits with neither a successful check or run after the last edit, nor an explicit statement that the change is unverified.
Secondary metrics are median loop length before success and prediction accuracy.

## Where the code is

| Part | Path |
|---|---|
| Pure rules shared by the daemon and the eval | `crates/noesis-episodes`: `evidence.rs`, `observe.rs`, `predict.rs`, `gate.rs`, `replay.rs` |
| Episode store | `crates/noesisd/src/store/episodes.rs` |
| Orchestration (IO around the rules) | `crates/noesisd/src/episodes.rs` |
| Hook entry points | `crates/noesis-cli/src/episode_hooks.rs` |
| Baseline | `crates/noesis-cli/src/eval.rs` |

## 1. Episodes (D4)

Every finished tool call becomes an **episode**, keyed by the host's `tool_use_id`, in `noesisd`'s SQLite store (`state.db`):
- **Recorded:** tool name, a summary (the command for Bash, the path for edits, never edit contents), kind (`edit`, `verify` or `other`), outcome, exit code, output tail and duration.
- **For Bash calls:** also the prediction and its verdict.

Hooks:

| Claude Code event | Command | RPC |
|---|---|---|
| `SessionStart` | `noesis hook session-start` | `session.start` |
| `PostToolUse`, `PostToolUseFailure` | `noesis hook post-tool` | `episode.end` |
| `Stop` | `noesis hook stop` | `session.stop` |

**Codex** (verified 2026-11-18, codex-cli 0.162.1, see [spike O5](spikes/o5-hook-surface.md#findings-codex)) uses the same commands for `SessionStart`, `PostToolUse` and `Stop`. The hook entry adapts its payload:
- the turn key is `turn_id`
- `apply_patch` is an edit of the paths in its patch
- the result of a call comes from the rollout file, because Codex fires `PostToolUse` even for failing commands and sends no exit code; if the rollout has no result after a short wait, the episode is recorded as `unknown`, which is never evidence
- predictions are read from the rollout

Verified end to end with `codex exec`: a failing `pytest` was recorded as `verify fail`, and an `apply_patch` fix was gated at `Stop`, after which the model said the change was unverified.

- **No `PreToolUse` hook.** The Post payload carries the ID, input, outcome and duration, so a Pre hook would only add a process launch per call. Commands are classified after stripping known wrappers such as `rtk`.
- **Failure policy (D2):** these are not safety paths. If `noesisd` is unreachable, the hook shows one warning per session and lets everything through.
- **Inspect:** `noesis episodes [--session ID] [--limit N]`.
- **Not built yet:** the append-only JSONL log of D4. SQLite is the only record so far.

## 2. Predictions (2.1, 2.2, 2.3, 2.5)

- **Capture:** `SessionStart` adds an instruction asking for a `predict: <expectation>` line before each consequential Bash command.
- **Read:** the line is read from the transcript after the call, joined by `tool_use_id`. If the call isn't in the transcript yet, the read is retried for up to 200 ms.
- **Diff on structured fields only:** success or failure (from which hook fired), then the number of failed tests if both sides give one. No model judges matches.
- **On a mismatch:** the Post hook adds `noesis prediction error: predicted success, observed exit 1 (...)` to the model's context.
- **On repeated mismatches:** after `investigate_after` mismatches in a row on the same command class, the message switches to investigation mode.
- **Deferred:** blocking edits while the model is lost (the `block_edits_when_lost` flag). It stays out until the advisory version has data showing it is needed.

## 3. Evidence gate (2.6)

At `Stop`, over the current turn's episodes (same `prompt_id`):
1. If `stop_hook_active` is true, allow. The host already re-prompted once; never loop.
2. If no code was edited, allow. "Code" means any edit except prose: `.md`, `.txt` and similar, plus `LICENSE`-style files without an extension.
3. If a **verification** succeeded after the last edit, allow. Verification is either:
   - a **check**: a known test runner, build, type checker or linter (`cargo test`, `pytest`, `tsc`, `node --test`, ...)
   - a **run**: code executed another way (a script by path, an interpreter on a file or with `-c`/`-n`, sourcing a script, a `make`/`just` target, `cargo run`)

   These never count: commands that only inspect, move files or talk to git; heredoc bodies; sourcing `.env` files.
4. Otherwise, block: either run the check that proves the change, or say explicitly that it is unverified and why.

**Edits however they were made.** Edit tools are not the only way files change: `sed -i`, a `python3 -c` that rewrites a file, a codegen script. After each tool call, `noesisd` takes a fingerprint of the repo's source files that differ from the turn's **base**, the commit checked out at the turn's first fingerprint in that repo:
- **How:** `git diff --name-only <base>` and `git ls-files --others`, both run with `GIT_OPTIONAL_LOCKS=0`, plus the contents of those files. It is read-only and takes about 20 ms on the repos measured.
- **Why a fixed base:** a `git commit` changes no file contents, so it must not change the fingerprint. A first version diffed against the current `HEAD`; committing after the tests emptied the diff and counted as an edit (caught live by this gate on its own author). A checkout or reset still counts, since contents change.
- **Excluded:** prose; caches, dependencies and compiled output wherever they are (`__pycache__`, `node_modules`, `*.pyc`, ...); `target`, `dist`, `build` and similar only while untracked.
- **Per repo:** fingerprints are compared only within the same repo root, so moving between repos is not an edit.
- **Read-only tools** (`Read`, `Grep`, ...) are fingerprinted only when they are the turn's first call, to set its baseline.

A call after which the fingerprint differs from the previous one counts as an edit, placed after the call's own event. So a verification that itself changed files is not evidence for those changes. The first fingerprint of a turn is the baseline: the user's own changes between turns are not attributed to the agent. Outside a git repo, only the edit tools count.

**Verified in a real session (2026-11-17)**, a `claude -p` run with the hooks installed through `--settings`:
- The session-start instruction made the model write a prediction.
- A wrong `predict: passes` was scored as a mismatch, and the prediction-error message reached the model, which explained what it had misunderstood.
- The stop after an untested fix was blocked.
- The model had been told not to rerun tests. It followed that over the hook and ended with "The fix is unverified ... Running `python3 -m pytest -q` would confirm it."

## 4. Baseline (D9)

`noesis eval false-done [DIR] [--sample N]` replays local Claude Code transcripts through the same rule. It prints counts only; `--sample` prints short excerpts to the terminal for hand-labeling.

First run, 2026-11-17:

| Corpus | Turns with code edits | Verified | Declared unverified | False-done |
|---|---|---|---|---|
| Interactive sessions (main profile) | 38 | 37 | 1 | **0 (0%)** |
| Scripted one-shot sessions (strategy-tuning lab worktrees) | 50 | 3 | 0 | **47 (94%)** |

**Calibration:** the first version of the rule counted only test runners as verification, and reported 6 false-done turns (15.8%).
Every one of the 6 turned out to be verified by hand:
- 4 by project validators, end-to-end scripts or `bash -n`
- 1, weakly, by an install script
- 1 was an edit to `LICENSE`

The rule was widened to count runs, and the spot-checked evidence in verified turns was then real (test runs, linters, end-to-end scripts, `plutil -lint`).
The one false route found, `. ./.env`, was excluded.

**What this means:**
- **Interactive sessions:** under the existing CLAUDE.md rules, the agent already verifies before claiming done. The gate should rarely fire there; its job is to keep it that way.
- **Scripted sessions:** most edit a parameter, cite a backtest run *before* the edit, and stop. This is where the gate changes behavior.
- **Still to do:** a human-labeled sample of 30 turns before the rate is trusted as a metric.

## 5. Ablation flags

`~/.noesis/config.toml`, all on by default:

```toml
[prediction]
episodes = true            # record episodes (everything below needs it)
predictions = true         # session-start instruction + Post-time scoring
surprise_context = true    # 2.3 mismatch message
investigate_after = 3      # 2.5 threshold; 0 disables
evidence_gate = true       # 2.6
tree_changes = true        # count working-tree changes as edits (git fingerprint)
```

## Known gaps

- **Subagent (sidechain) tool calls** are not part of the parent turn.
- **Tree changes are per repo, not per session.** Two agents working in the same checkout see each other's edits; one may be gated for the other's change (once per turn, by the loop guard). Separate worktrees avoid this.
- **An edit made by the first call of a turn** is part of that turn's baseline, so it is not seen unless it went through an edit tool.
- **The baseline (`noesis eval`) cannot replay tree changes**: transcripts do not record the working tree, so it applies the tool-based rule only.
- **The baseline (`noesis eval`) reads Claude Code transcripts only**, not Codex rollouts.
- **Test counts** are summed over every `N passed` / `N failed` in the output, so runners that print both suite and test totals (jest) double count.
