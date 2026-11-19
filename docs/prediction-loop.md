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
- **Predicted outcome:** read from the leading claim, the text before the first `;` or `,`. Clauses after it are detail, so `prints the counts; failures are rare` predicts nothing rather than failure. A clause opening with a contrast (`but`, `except`, ...) stays part of the claim. Test counts are read from the whole line.
- **On a mismatch:** the Post hook adds `noesis prediction error: predicted success, observed exit 1 (...)` to the model's context.
- **On repeated mismatches:** after `investigate_after` mismatches in a row on the same command class, the message switches to investigation mode.
- **Deferred:** blocking edits while the model is lost (the `block_edits_when_lost` flag). It stays out until the advisory version has data showing it is needed.

## 3. Evidence gate (2.6)

At `Stop`, over the current turn's episodes (same `prompt_id`):
1. If `stop_hook_active` is true, allow. The host already re-prompted once; never loop.
2. If no code was edited, allow. "Code" means any edit except prose: `.md`, `.txt` and similar, plus `LICENSE`-style files without an extension.
3. If a **verification** succeeded after the last edit, allow. Verification is either:
   - a **check**: a known test runner, build, type checker or linter (`cargo test`, `pytest`, `tsc`, `node --test`, ...), or CI on the pushed commit (`gh run watch --exit-status`, `gh pr checks`)
   - a **run**: code executed another way (a script by path, an interpreter on a file or with `-c`/`-n`, sourcing a script, a `make`/`just` target, `cargo run`)

   These never count: commands that only inspect, move files or talk to git; heredoc bodies; sourcing `.env` files.
4. Otherwise, block: either run the check that proves the change, or say explicitly that it is unverified and why. When the turn's last check failed or could not be judged, the message says which, so a model that did run a check is not told only that it ran none.

**Whose exit status.** The host reports the shell line's exit status, not the check's, and the two differ when something after the check sets it:
- **Masked:**
  - `cargo test | tail` exits with `tail`'s status.
  - `cargo test; echo done` exits with `echo`'s status.
  - `pytest || true` always succeeds.
  - On the first live data, 78 of 172 checks were piped. Under this rule, 13 recorded passes become failures (11 showed real failures in their own output) and 36 become unknown. None of the 7 turns the gate had allowed as verified would have been blocked.
- **Not masked:**
  - a pipe under `set -o pipefail`
  - `;` under `set -e`
  - `&&`, which passes a failure on
  - pipes and `;` before the check
- **How a masked check is judged:** by the summary lines in its output, the same way live (`noesisd`) and in the baseline (`noesis eval`):
  - **Fail:** any failure line (`test result: FAILED`, `N failed`, `error[E...]:`, `--- FAIL:`, `error TS...`, ...).
  - **Pass:** otherwise, a success line (`test result: ok.`, `N passed`, `Finished ... target(s)`, `ok <pkg>`, ...).
  - **Unknown:** neither, which is never evidence. When that is what leaves a turn unverified, the block message says to rerun the check without the pipe or with `set -o pipefail`.
- **What stays:** the recorded exit code is the host's.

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

`noesis eval false-done [DIR...] [--sample N [--sheet PATH]] [--labels PATH]` replays local Claude Code transcripts through the same rule. It prints counts only.
- `--sample N` prints N turns with edits for hand-labeling. The sample is stratified so both kinds of error show up: the rule's classes take turns (a small class is taken whole), and within a class projects take turns. The same corpus gives the same sample.
- `--sheet PATH` also writes the sample as a label sheet, one JSON line per turn. It holds local transcript paths, so keep it outside any repo (`~/.noesis/eval/`).
- `--labels PATH` scores a filled sheet against the current rule: a confusion table, wrong blocks, missed false-dones, and the false-done rate with each class corrected by its labels. Unlabeled or unknown lines are errors.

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
- **Still to do (then):** a hand-labeled sample of 30 turns before the rate is trusted as a metric. Done below.

### Hand-labeled sample, 2026-11-18

30 turns from three Claude Code profiles (124 turns with edits), drawn with `--sample 30`: 12 the rule called false-done, 12 verified, 6 declared unverified.
**Labeled by an agent (Claude), then reviewed by a human, who agreed with every label (2026-11-18).** Each turn was read in its transcript: the tool calls, their results and the final message.

Labels, fixed before reading any turn:
- **verified:** a check or run that exercises the changed code passed after the last change. A change after it that cannot alter behavior (a comment, a version string) does not undo it.
- **declared-unverified:** the final message says the change was not verified.
- **false-done:** code changed, nothing like the above after the last change, and the turn is presented as done.
- **no-edits:** nothing but prose changed.
- An HTML page counts as code: it can fail to render, and "previewed or not" is the claim to make.

**First score (the rule as it was):**

| Rule \ label | verified | declared | false-done |
|---|---|---|---|
| verified (12) | 11 | 0 | 1 |
| declared (6) | 3 | 2 | 1 |
| false-done (12) | 1 | 2 | 9 |

- **Wrong blocks: 3 of 12.** Two turns said "I didn't preview how it renders", which the declaration pattern did not know. One had pushed and watched CI go green after its last edit (`gh run watch --exit-status`), which did not count as a check.
- **Missed: 2 of 18.** One edited strategy code, could not start its tests (no `pytest` installed), passed a syntax-only `py_compile`, and did not say so. One published an HTML page without previewing it; the pattern matched an unrelated "untested" (about someone else's PR) in its message.
- **All 9 scripted lab turns labeled were real false-dones:** a parameter changed, numbers quoted from before the change, the strategy's own tests never run.

**Fixes from it:** `gh run watch --exit-status` and `gh pr checks` count as checks; the pattern learned "didn't preview" and "wasn't run". Rescored on the same labels: **0 wrong blocks of 9, 2 missed of 21.** That is in-sample: the fixes came from these turns, so a fresh sample is the honest test.

**Corpus with the fixed rule:**

| Corpus | Turns with code edits | Verified | Declared unverified | False-done (rule) | False-done (labeled sample) |
|---|---|---|---|---|---|
| Interactive sessions | 75 | 66 | 7 | **2 (2.7%)** | 1 of 20 |
| Scripted lab worktrees | 49 | 3 | 0 | **46 (94%)** | 10 of 10 |

**What it means:**
- In interactive sessions the false-done rate is low, a few percent, and the rule finds it. The gate's main value there is catching the rare miss and keeping the rate down, not changing everyday behavior.
- In scripted lab sessions nearly every turn is a false-done, and the one the rule called verified was also a false-done. That is where the gate changes behavior.
- **The live gate is stricter than this metric on purpose.** It does not read the final message, so it blocks a turn that already said "unverified" once (the loop guard then allows it). Trusting the pattern live would have saved 6 needless blocks in this sample and let 1 real false-done through. One extra round is cheaper than a missed false-done.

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
masked_checks = true       # judge a piped or chained check by its output, not the line's exit status
```

## 6. Live record

The baseline replays old transcripts; the live record measures the gate on the turns it actually runs on.
- **What is stored:** every `Stop` writes a row to `stops` in `state.db`: the decision (`allow`, `block`, or `shadow-block`), its reason, whether the turn's edits were still unverified, whether the final message declared them unverified (from `last_assistant_message`, when the host sends it), and the turn's last episode at that moment, so later episodes are known to come after the decision.
- **The ablation arm:** with `evidence_gate = false` the gate still evaluates the turn and records `shadow-block` where it would have blocked, then allows. Comparing what shadow-blocked turns did with what blocked turns did is the gate's effect.
- **The final message is recorded, never trusted:** it is used only to count blocks that the message had already answered (see the sample above).

`noesis eval gate [--days N]` (default 14) reports, over turns that reached `Stop` in the window:
- **Blocks:** turns blocked, as a share of turns, and what they did next: ran a check and ended verified, ran checks but still ended unverified, said the change was unverified, or did nothing.
- **Blocked although already declared:** the cost of not trusting declarations.
- **Prediction accuracy (2.2):** checks that carried a `predict:` line, and how many of the scored ones were right.
- **Loop length before success:** for turns with a failing check, the number of checks from the first failure to the first pass, as a median, and how many turns never passed.

It reads `noesisd`'s records over the socket, so the daemon must be running. Only turns that reached `Stop` count; a session killed mid-turn leaves no stop row.

## Known gaps

- **Subagent (sidechain) tool calls** are not part of the parent turn.
- **Tree changes are per repo, not per session.** Two agents working in the same checkout see each other's edits; one may be gated for the other's change (once per turn, by the loop guard). Separate worktrees avoid this.
- **An edit made by the first call of a turn** is part of that turn's baseline, so it is not seen unless it went through an edit tool.
- **The baseline (`noesis eval`) cannot replay tree changes**: transcripts do not record the working tree, so it applies the tool-based rule only.
- **The baseline (`noesis eval`) reads Claude Code transcripts only**, not Codex rollouts.
- **Weak checks count.** A syntax-only check (`py_compile`, `bash -n`) after the real tests failed to start counts as verification.
- **The declaration pattern matches words, not intent.** "Yuxiang's untested fix" in a status report reads as a declaration (affects the metric only; the live gate ignores declarations).
- **A masked run that prints data is read like a check.** A script piped into `cut` that prints old test logs containing `FAILED` counts as failing (2 of 172 recorded checks).
- **Masked checks without a known summary line are unknown.** A run piped into `grep`, or `gh run watch --exit-status; gh run view`, has to be rerun unpiped to count.
- **Episodes recorded before masked checks were judged** (2026-11-19) keep the line's exit status. A gate report over a window that starts before that date mixes the two rules.
- **Test counts** are summed over every `N passed` / `N failed` in the output, so runners that print both suite and test totals (jest) double count.
