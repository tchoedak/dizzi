# Prediction loop and evidence-gated done (build item 1)

Status: **Proposed.** Ideas: [inspiration 2.1-2.6](inspiration.md#2-prediction-error-drives-the-core-loop).
Grounded in [spike O5](spikes/o5-hook-surface.md). Runs in Phase 1 (D3) through Claude Code hooks.

**Deciding metric:** false-done rate, meaning turns that end after code edits with neither observed passing verification nor an explicit "unverified" statement.
Secondary metrics are median loop length before success and prediction accuracy.

## 1. Episodes first (D4)

Every tool call becomes an **episode**, keyed by `tool_use_id`, in `noesisd`'s SQLite store:

```
episode(id = tool_use_id, session_id, prompt_id, cwd, tool,
        input_pre, input_post,          # differ when another hook rewrites (spike O5)
        outcome: ok | fail | interrupted, exit_code, output_head,
        duration_ms, prediction, verdict: match | mismatch | none,
        started_at, ended_at)
```

- `noesis hook pre-tool` / `post-tool` / `post-tool-failure` / `stop` are new subcommands. Each sends one RPC to `noesisd` (`episode.begin`, `episode.end`, `session.stop`).
- The latency budget is 50 ms per hook.
- Episodes replace transcript UUIDs as `fb:` anchors, as planned in feedback-loop.md section 1, and they are what the later trace viewer draws.
- **Failure policy (D2):** these paths are not safety paths.
  - If the daemon is unreachable, the hook prints a one-line `systemMessage` warning and lets the call through.
  - It never blocks and never fails silently.

## 2. Predictions (2.1, 2.2)

- **Capture:** a `SessionStart` hook adds one instruction to the session context: before a consequential Bash command (tests, builds, migrations, scripts), write one line `predict: <expectation>`.
- **Read:** the line is read from the transcript **at Post time**, joined by `tool_use_id`, with a bounded retry of up to 200 ms. It is not read at Pre time, because the spike showed the transcript is not flushed yet then.
- **Structured diff** on what the hooks give us:
  - exit class: success means `PostToolUse` fired; failure means `PostToolUseFailure`, which carries `Exit code N`
  - test counts (`N passed`, `N failed`), parsed from both raw and compressed output
  - anything else gets verdict `none`; no model is used to judge a match in this item
- **Surprise -> attention (2.3):** on a mismatch, the Post hook injects `additionalContext` like `noesis: predicted pass, observed exit 1 (3 failed). Re-read the failure before editing again.`
- **Repeated surprise -> investigate (2.5):** after 3 consecutive mismatches on the same target (same command class and cwd), the context switches to investigation mode.
  - Blocking edits through a `PreToolUse` deny is behind a separate flag, off by default until the advisory version has data.

## 3. Evidence gate (2.6)

At `Stop`:
1. If `stop_hook_active` is true, allow. The host already re-prompted once; never loop.
2. If no file was edited this turn, allow. "Edited" means an Edit, Write, MultiEdit or NotebookEdit episode.
3. If a **verification episode** succeeded after the last edit, allow.
   - Verification means a command matching the repo's evidence patterns, observed with outcome `ok`.
   - Default patterns: `cargo test|clippy|build|check`, `pytest`, `npm|pnpm|yarn test`, `go test|vet`, `make test|check`.
   - A repo can extend them in `.noesis/evidence.toml`.
4. Otherwise **block** with: `noesis: files changed after the last observed verification. Either run the check that proves this change, or say explicitly that it is unverified and why.`

The second option is deliberate. The spike showed a bare "run the tests" overrides a user who said not to.
The gate's job is to remove *false* claims of done, not to force tests the user declined.

## 4. Baseline before mechanism (D9, small)

Before any of this changes behavior, `noesis eval false-done <transcripts-dir>` replays existing local Claude Code transcripts:
- It rebuilds episodes from them.
- It applies the gate's rule offline.
- It reports the false-done rate, broken down by repo.

The data stays on the machine, and the output is counts only.
Before the number is trusted, 30 sampled turns are hand-labeled to measure the heuristic's precision. The labeling is done with the human; no session text is committed.
The same command then runs on sessions recorded with the gate on, which gives the comparison.

## 5. Ablation flags

`~/.noesis/config.toml`, all default on except where noted:

```toml
[prediction]
episodes = true            # record episodes (needed by everything below)
predictions = true         # SessionStart instruction + Post-time diff
surprise_context = true    # 2.3 mismatch context
investigate_after = 3      # 2.5 threshold; 0 disables
block_edits_when_lost = false
evidence_gate = true       # 2.6
```

## 6. Build order

1. Episode store, the four hook subcommands, and `noesis episodes` (list and show), with tests over synthetic hook payloads.
2. `noesis eval false-done` over transcripts, giving the baseline number.
3. The evidence gate behind its flag.
4. Predictions and surprise context.
5. Install the new hooks globally, the same way as item 0, and compare after a week of use.

## Known gaps

- Edits made through Bash (`sed -i`, heredocs) are not seen as edits in v1. Adding a cheap `git status` diff at `Stop` would close this.
- Codex adapter: same event names, but unverified (spike O5).
