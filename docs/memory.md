# Place-indexed memory and sleep (build item 2)

Status: **Slices 1-4 built** (section 8): memories surface on Claude Code and Codex with the withheld arm and recall checks; sleep forms new ones from recent sessions, judges the ones that were shown, revises its own, and reshapes weights; `dizzi eval memory` reports whether any of it helps.
Ideas: [inspiration 3](inspiration.md#3-sleep-offline-consolidation) (sleep) and [4](inspiration.md#4-memory-that-is-cheap-to-carry) (place-indexed memory), under principles P1, P3 and P4.
Storage follows [D4](decisions.md#d4-storage---proposed-sqlite--append-only-episode-logs). Hooks are the ones [spike O5](spikes/o5-hook-surface.md) verified.

## Where the code is

| Part | Path |
|---|---|
| Pure rules: places, globs, verifiers, remote normalization, ranking, the withheld draw, rendering | `crates/dizzi-memory` |
| Memory store (`memories`, `surfacings`, `recall_checks`) | `crates/dizzid/src/store/memory.rs` |
| Orchestration: repo resolution, recall checks, recording, `dizzi memory add` validation | `crates/dizzid/src/memory.rs` |
| Hook path: the `episode.end` reply carries the episode's message, then the memory block | `crates/dizzid/src/server.rs` |
| Sleep, pure: digest, checks on proposals, judgments and revisions, output schema, instructions, reshaping arithmetic, the diff | `crates/dizzi-memory/src/{digest,proposal,reshape,diff}.rs`; prompts from transcripts in `crates/dizzi-episodes/src/prompts.rs` |
| Sleep, IO: gathering, verifying and decaying, the model step, applying, writing, delivery, the idle scheduler | `crates/dizzid/src/sleep.rs`; the read-only launch in `crates/dizzid/src/feedback/fixer.rs` |
| Report, pure: arm assignment, turn outcomes, the correction heuristic, the interval | `crates/dizzi-memory/src/report.rs` |
| Report, IO: gathering turns and next prompts, the seeded-recall fixture | `crates/dizzid/src/memory_report.rs` |
| CLI | `dizzi memory add / list / show / reject`, `dizzi sleep [--days N] [--dry-run]`, `dizzi eval memory [--days N]` (`crates/dizzi-cli/src/eval_memory.rs`) |

```sh
dizzi memory add --place 'path:crates/dizzid/src/store/*.rs' \
  --verify 'contains:crates/dizzid/src/store/episodes.rs:fn add_column_if_missing' \
  "Existing state.db files are never recreated: a new column needs add_column_if_missing() in open(), not just a SCHEMA edit."
```

`add` checks everything up front: the place must match a file in the repo, the cue must compile, the text must be at most 280 characters and contain no secret, and the verifier must hold now.

**Deciding metric:** do surfaced memories change outcomes?
- Measured by withholding a random share of surfacings and comparing the turns that got them with the turns that didn't (section 6).
- Secondary metrics: memory precision, stale rate, store size, tokens spent on memory, and the share of sleep proposals the human rejects.
- **Kill criterion:** if, after 200 surfacings, the turns that got memories are no better than the withheld ones, item 2 is turned off and the reason recorded here.

## 0. What the baseline says

Measured 2026-11-19 over 301 past Claude Code sessions in 35 projects (local transcripts, counts only):

| Question | Result |
|---|---|
| Sessions that touch (read or edit) a file an earlier session in the same project touched | 142 of 219 with file touches (65%) |
| File touches that revisit a file from an earlier session | 341 of 970 (35%) |
| Failing commands whose command class and normalized error line match an earlier session's failure | 30 of 384 (8%) |
| Sessions with such a recurring failure | 17 of 106 with failures (16%) |
| Calls from a failure to the next success of the same command class | median 1, first-seen and recurring alike |

What this means for the design:
- **Places recur; failures mostly don't.** "Last time this exact error happened, the fix was X" has little room to help: repeats are rare, and they are already fixed in about one call.
- **So the design leads with place-indexed memory (4.1).** Error cues (4.2) narrow which memories at a place surface; they are not a separate retrieval path.
- **Revisits are common, so surfacing must be tightly budgeted.** One memory per file at 35% of touches would quickly become the session-start dump that P1 exists to remove.
- **Limits of this baseline:**
  - Claude Code transcripts only.
  - The signature is the first error-looking line with paths and numbers stripped, so it may undercount recurrences that are worded differently.
  - A revisit shows that memory has a place to attach. It doesn't show that the memory would help.

## 1. What a memory is

One short claim, true at the place it is attached to and checkable there.

| Field | Meaning |
|---|---|
| `repo_id` | Normalized remote URL, else the repo root path (D4) |
| `place` | `path:<repo-relative path or glob>` or `cmd:<command class>`, e.g. `path:crates/dizzid/src/store/*.rs`, `cmd:cargo test` |
| `cue` | Optional error signature that must also match, e.g. a `cmd:` memory that applies only when `database is locked` appears in the output |
| `text` | At most 280 characters, imperative or factual, e.g. "Schema changes here need a migration in `migrate()`; existing `state.db` files are not recreated." |
| `verifier` | Optional declarative check (section 4) |
| `evidence` | The episode ids and session ids it was formed from |
| `weight`, `state` | Strength in `[0, 1]`; state is `probation`, `active`, `stale`, `archived` or `rejected` |

Not memories:
- Anything the repo already says in `AGENTS.md`, `CLAUDE.md` or docs. The sleep job is given those files and must not restate them.
- Session-specific facts ("the user wants a PR").
- Secrets: text is redacted (D8) before it is stored.

Memories live in `~/.dizzi/state.db`, never in the repo (D4).

## 2. Surfacing: walking into a place (4.1, 4.2, 3.6)

**Hook:** none new. `PostToolUse` already sends every call to the daemon as `episode.end`. The reply gains an optional memory block, which the hook returns as `additionalContext`. Spike O5 verified that this reaches the model on both hosts.

**Places a call walks into:**
- `Read`, `Edit`, `Write`: `file_path`.
- `apply_patch` (Codex): the paths in the patch.
- `Bash`: each command in the line (split and stripped of wrappers like `rtk` the same way `evidence.rs` does), plus repo-relative paths found among its arguments. A `cmd:` place matches a command that starts with its words. This covers `cat`, `sed -n`, `rg` and similar reads, which is how Codex reads files.

**Why Post is early enough:**
- Claude Code refuses an `Edit` of a file that wasn't read first, so a memory attached to a file arrives on the `Read`, before any edit.
- Codex has no such rule. It usually reads before patching, but a memory can arrive after a blind patch. Surfacings record whether they came before or after the first edit to the place, so this gap is measured, not assumed.
- Adding `PreToolUse` would cost a process launch per call. That isn't worth it until the measurement says Post is too late.

**Selection, all in the daemon, no model:**
1. Find candidates: memories whose `place` matches and whose `cue`, if any, matches the output.
2. Skip any already surfaced in this session (habituation).
3. Re-check on recall (3.6): run the candidate's verifier. If it fails, don't surface it; mark it `stale` for the next sleep.
4. Rank by weight; take at most `max_per_call` (default 2) and at most `max_chars_per_session` (default 2000).
5. Withhold step (section 6): each selected surfacing is withheld with probability `withhold_rate` and recorded as `withheld`. The draw is a hash of the session and memory ids, so it is independent of the turn and stable when a hook is retried. Both arms count against the budgets, so selection is identical in each.

**Format:** one block, tagged so the model and the transcript reader can tell it apart from tool output:

```
dizzi memory (from earlier work in this repo):
- Existing state.db files are never recreated: a new column needs add_column_if_missing() in open(), not just a SCHEMA edit. [m-dbc71c, path:crates/dizzid/src/store/*.rs]
```

When the episode loop also has a message for the call (a prediction error), that message comes first and the memory block follows.

**Failure policy:** not a safety path. If memory lookup fails, the error is logged and the call gets no memory; the episode is still recorded. A surfacing that cannot be recorded is not shown, so nothing reaches the model outside the measurement.

## 3. Sleep: forming and reshaping memories (3.1-3.5)

Slice 2 forms memories: digest, model step, checks, writing, the diff. Slice 3 adds judging surfacings, rewriting, merging, archiving, spaced verification and the weight arithmetic. Both are built.

**When:** the daemon checks every 5 minutes and runs when no episode has arrived for 30 minutes and no run started in the last 20 hours. `dizzi sleep` runs it on demand; `--dry-run` runs the model and the checks but writes nothing and delivers nothing.

**Window:** sessions since the start of the last run that completed (`ok` or `nothing`); 7 days on the first run. A failed run does not move the window, so its sessions are read again; anything it did write is then caught as a duplicate.

**Sessions launched by dizzi are invisible to dizzi:** the sleeper runs with `DIZZI_HOOKS=off`, which turns every `dizzi hook` into a no-op, so a sleep run records no episodes, gets no memories and is never gated.

**Input:** a digest of each session since the last sleep, built deterministically by the daemon, not by a model. It holds only the moments that suggest something was worth knowing:

| Moment | Why it matters |
|---|---|
| A user prompt that corrects the agent ("no, use X", "that's wrong") | The strongest signal that something was not known |
| Prediction mismatches (2.4: surprise tags episodes for replay) | The agent's model of the code was wrong |
| A failure followed by a fix, with the edits between them | A pitfall and its remedy |
| Evidence-gate blocks | The agent ended unchecked here |
| Feedback notes (`fb:`, item 0) | The human named the problem |
| Surfacings and the turn around them | So sleep can judge whether each memory was used (slice 3) |

As built:
- Each moment carries a reference the model must cite: `e:<episode id>`, `p:<session>:<n>` for prompts, `b:<session>:<seq>` for gate blocks, `fb-...` for notes.
- Text is bounded to 500 characters per excerpt, keeping head and tail.
- Prompts are the human's own (host-injected AGENTS.md blocks, environment context, command wrappers and hook feedback are dropped), the latest 20 per session. Recognizing a correction is left to the model.
- A session is read when it has a signal or at least two prompts.
- A repo's digest is capped at 40,000 characters, sessions with the most signals first, and at most 3 repos are consolidated per run.
- The digest is redacted (D8) before the model sees it.

**Model step:**
- Runs in a fresh context, read-only, in the repo, through the same launcher kinds as the feedback fixer (`[memory.sleeper] kind = "auto"`, the default, which picks Codex, else Claude Code, else dizzi's own agent; or `"codex"`, `"claude"`, `"dizzi"` or `"command"`).
  - Codex: `codex exec -s read-only --ephemeral --output-schema`.
  - Claude Code: `-p` with only `Read`, `Grep` and `Glob` allowed.
- It is told to read `AGENTS.md` and `CLAUDE.md`, and the digest lists the repo's existing and rejected memories.
- It returns JSON with:
  - at most `max_new_per_repo` (default 5) proposals: place, cue, text, verifier, evidence, why
  - a judgment of each shown surfacing in the digest (`s:<n>`, listed with the call it came on and the agent's next 8 calls): `used`, `ignored` or `wrong`, with why
  - revisions of memories sleep wrote: `rewrite` (new text and verifier), `merge` (into another memory, which may get new text if sleep wrote it too) or `archive`
- **Human-written memories are never changed by a model.** Their text is the human's; they decay, go stale and can be a merge target, but a rewrite, or a merge that gives them new text, is dropped. Decided 2026-11-20: a reviewed claim should not drift without review.

**Validation, in the daemon, before anything is written:**
- the output matches the schema
- each place exists in the repo, or the glob matches at least one file
- each verifier passes now
- the text is short enough and comes out of redaction unchanged
- every cited reference is in the digest it was given, and there is at least one
- no near-duplicate already exists: word overlap of at least 0.5 at the same place, or 0.8 anywhere, against existing (not archived) and rejected memories and the run's other proposals
- a judgment names a shown, unjudged surfacing from the digest, once
- a revision names a live memory sleep wrote, at most one revision per memory per run (a merge counts for both); new text passes the same text, verifier and redaction checks as a proposal

Writing:
- An answer that is not valid JSON, a sleeper that fails or times out (`sleep_timeout_secs`, default 900): nothing from that repo is applied, and the run is `failed`.
- An item that fails a check is dropped and listed in the diff with its reason.
- Everything the run changes (new memories, judgments, revisions, weights and states in every repo) is written in one transaction at the end; if it fails, nothing is written and the run is `failed`.

**Reshaping, deterministic** (`crates/dizzi-memory/src/reshape.rs`):
- *Where:* only memories of repos worked in since the last sleep. Decided 2026-11-20: decaying every memory every sleep would archive a whole repo's memories after two weeks away, though none had a chance to be used.
- *Order:* due verifiers run and weights decay before the model step, so the digest shows current states; judgments and revisions apply after it; archiving comes last.
- *Downscaling (3.3):* each sleep multiplies the weight by `decay` (default 0.85), squared without a verifier.
- *Strengthening:* a passing verifier adds 0.05, and a surfacing judged `used` adds 0.3. Weights stay at most 1.
- *Confirming:* a `probation` memory becomes `active` when a surfacing is judged `used` or its verifier passes on a later sleep.
- *Weakening:* a surfacing judged `wrong`, or a failing verifier, sends the memory to `stale`: not surfaced, and listed in the digest for a rewrite or archive. A later verifier pass does not revive it, since it may be stale for a wrong judgment; a rewrite does, as `probation` again with at least weight 0.3.
- *Archiving:* below 0.1, a live memory is `archived`. Archived memories are kept for the eval, never deleted.
- *What the defaults mean:* an unused sleep memory without a verifier is archived after 4 sleeps in its repo; an unused human one with weight 1 and no verifier after 8.

**Reviewable output (3.5):**
- Each run writes a memory diff (added with evidence, dropped with reasons, failures) to `~/.dizzi/sleep/<date>-<run>.md` and delivers it to agent-inbox as topic `dizzi-sleep` (daily cadence). Every run is delivered, including empty and failed ones, so a missing edition means sleep did not run. A delivery failure is recorded on the run, never dropped.
- The run's digest, instructions, answer and agent log stay in `~/.dizzi/sleep/<run>/<repo>/` (0600), for auditing what the model saw.
- `dizzi memory` lists, shows, rejects and adds by hand.

**Out of scope for item 2:**
- recombination across episodes (3.4)
- hierarchical summaries (4.5)
- the JSONL episode log (D4)

They come later, if the metric says memory pays.

## 4. Verifiers (4.3, 4.4)

Declarative only, evaluated by the daemon in-process:

| Verifier | Holds when |
|---|---|
| `exists:<path>` | The path exists |
| `contains:<path>:<regex>` | The file matches the regex |
| `absent:<path>:<regex>` | The file does not match |

**No shell commands.** A model writing commands that run unattended, again and again, is the kind of action P6 says must not happen without a deterministic guard, and a regex over a file covers most "this is still how the code is" claims.

**Without a verifier:** a memory decays twice as fast. Its truth can only be maintained by being used.

**Spaced verification (4.4):** sleep runs each memory's verifier when its `next_verify_at` is due (the first sleep after it is written or rewritten). A pass doubles the interval (2 days after the first pass, up to 64); a failure marks the memory `stale` and resets it to 1 day. A verifier that cannot run is logged and changes nothing.

## 5. Store

Tables in `state.db`, owned by `MemoryStore`:
- `memories` (built): the fields of section 1, plus `created_at`, `updated_at`, `next_verify_at`, `verify_interval_days` and `merged_into`.
- `surfacings` (built): `memory_id`, `session_id`, `prompt_id`, `tool_use_id`, `arm` (`shown` or `withheld`), `before_first_edit` (null for `cmd:` places), `chars`, `at`, and `judgment` with `judged_at`, set by sleep for shown surfacings only. At most one per memory per session.
- `recall_checks` (slice 4): `memory_id`, `session_id`, `held`, `at`, one row per verifier check before surfacing, for the stale rate.
- `sleep_runs` (slice 2): `started_at`, `finished_at`, `status`, the proposal counts, `error`, `diff_path`.

The pure parts live in `crates/dizzi-memory`:
- place matching and selection (built)
- reshaping arithmetic, digest building and proposal validation (slices 2-3)
- the report's arithmetic (slice 4)

They have no IO, so the eval can replay them.

## 6. Measuring it

**Withheld arm:**
- Every selected surfacing is shown or withheld at random (`withhold_rate`, default 0.3), and both are recorded.
- This is the item 1 shadow-block idea applied per surfacing. It gives a causal comparison on live work, which no replay of old transcripts can.

**Per-turn outcomes compared between arms:**
- gate blocks
- failed checks after the surfacing
- loop length before success
- edits to the same place repeated within the turn
- user corrections in the next prompt

**Other metrics:**

| Metric | Source |
|---|---|
| Precision: share of shown memories judged `used` | Sleep judgments; model-judged, so a supporting metric only |
| Stale rate: share of recall checks that fail, and of memories rejected by the human | `surfacings`, `memories` |
| Store size and tokens surfaced per session | `memories`, `surfacings` |
| Proposals rejected by the human | `dizzi memory reject` counts |
| Recall on seeded facts | An eval fixture: memories seeded at known places, a scripted session walking into them |

All of these are printed by `dizzi eval memory --days N` (built 2026-11-21).

**How the comparison is computed:**
- **The unit is a turn** (session and prompt) with at least one surfacing.
  - It takes the arm of its first surfacing.
  - Using "any surfacing shown" instead would bias it: with draws per memory, a turn with more memories is more likely to have one shown, and such turns may be harder.
  - Later surfacings in the turn can fall on the other arm. Those turns are counted as mixed and stay on the first arm, which dilutes a difference but does not bias it.
- **Outcomes count from the surfacing's tool call to the end of the turn:**
  - gate blocked: a `block`, or a `shadow-block` with the gate off
  - a check failed
  - a file already edited in the turn was edited again
  - the next prompt corrected the turn
  - loop length: checks from the first failure to the first pass
- **Next prompt:** the first prompt in the session's transcript at or after the turn's last episode or stop.
- **Corrections:** a wording heuristic (`is_correction`: "no, ...", "that's wrong", "still failing", "you didn't ..."). It misses polite corrections and catches some instructions, but it errs alike in both arms.
- **The difference:** shown minus withheld, with a 95% Agresti-Caffo interval. It is printed only once both arms have 20 turns. Below that the rates are printed and the difference is not.

**Seeded recall** runs in the daemon against its live surfacing config, with withholding off, on a scratch repo and store:
- Six memories are seeded, and a scripted session walks into them: a read, a glob edit, a shell read from a subdirectory, a command with and without its cue, and a Codex patch.
- It also walks where nothing should surface: a second visit in the session, another file, and a memory whose verifier no longer holds.
- It reports expected surfacings hit, unexpected ones, and one line per wrong step.
- The default config scores 5 of 5 with 0 unexpected, which `cargo test` asserts. `surface = false` scores 0, and `verify_on_recall = false` surfaces the stale memory.

## 7. Ablation flags

Built, in `~/.dizzi/config.toml`:

```toml
[memory]
surface = true          # 4.1: attach memories to tool calls
verify_on_recall = true # 3.6: check before surfacing
withhold_rate = 0.3     # section 6: 0.0 shows everything; must be in [0, 1]
max_per_call = 2
max_chars_per_session = 2000
```

Slice 2 (built):

```toml
sleep = true            # 3.2: form memories offline
sleep_idle_minutes = 30
sleep_every_hours = 20
sleep_timeout_secs = 900
max_new_per_repo = 5

[memory.sleeper]
kind = "auto"           # or "codex", "claude", "dizzi", or "command" with argv
```

Slice 3 (built):

```toml
decay = 0.85               # 3.3; above 0, at most 1; 1.0 turns downscaling off
judge = true               # sleep judges shown surfacings and revises its own memories
spaced_verification = true # 4.4: run due verifiers during sleep
```

## 8. Build order

Each slice ships on its own and can be measured before the next starts:

1. **Store, hand-added memories, surfacing with the withheld arm, recall checks.** Built 2026-11-19.
   - This is a tracer bullet: it measures whether a memory at a place changes the turn, using memories the human wrote with `dizzi memory add`, before any model writes one.
2. **Sleep forming memories.** Built 2026-11-19.
   - Digest, model step, validation, diff to agent-inbox, `dizzi memory reject`.
3. **Reshaping.** Built 2026-11-20.
   - Decay, judgments, revisions, spaced verification.
4. **`dizzi eval memory`** and the seeded-recall fixture. Built 2026-11-21.

## Decided

- **Sleep's new memories surface before the human reviews them** (2026-11-19).
  - They start as `probation` with weight 0.3, marked unreviewed in the diff.
  - They become `active` once a surfacing is judged `used` or a verifier passes on a later sleep.
  - `dizzi memory reject` is the veto. A rejected memory never surfaces again, and its place and text are passed to later sleeps as an example of what not to propose.
  - Why: waiting for approval would make memory grow only as fast as review attention, the scarcest resource, and leave the withheld arm empty.
- **No `dizzi eval memory-baseline`** (2026-11-22).
  - It was to be the repo version of section 0's measurement, rerunnable and extended to Codex rollouts.
  - Why dropped: section 0 already did its job, choosing place-indexed memory. A revisit rate cannot say whether memory helps; the withheld comparison in `dizzi eval memory` does, and it already counts Codex surfacings.
  - Revisit if the kill criterion fires, to tell "too few places to attach" from "memories did not help".
- **Which model runs sleep:** `codex` by default, as for the fixer, because it suits non-interactive background work. This is a config value, not a design choice.

## Known risks

- **The agent may ignore a surfaced memory, or obey a wrong one.**
  - The withheld arm measures the first.
  - Recall checks and `wrong` judgments limit the second.
  - Neither prevents it.
- **Regex verifiers check wording, not meaning.** A memory can pass its verifier and still be wrong.
- **Precision depends on a model judging "used".** It informs weights, but never decides whether item 2 stays. The withheld arm decides that.
- **Bash path extraction is heuristic.** A path built from variables or globs is missed, which loses a surfacing; it never surfaces a wrong one.
