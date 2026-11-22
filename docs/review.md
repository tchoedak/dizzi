# Second-model review (build item 5)

Status: **designed and built 2026-11-22** (Claude Code; Codex hosts are not reviewed yet, see section 6).
Ideas: [inspiration 11.1](inspiration.md#11-ambidexterity) (an asymmetric model pair: one model writes, a different one reviews), under 15 (every mechanism earns its place).
Built on items 0-2: the read-only agent launch from the fixer and sleep, the turn and gate records from item 1, and the withheld comparison from item 2.

## Where the code is

| Part | Path |
|---|---|
| Pure rules: eligibility, the reviewer's brief and schema, parsing findings, the wake message, the report | `crates/noesis-review` |
| Store (`reviews`) | `crates/noesisd/src/store/reviews.rs` |
| Orchestration: claiming a turn, the arm draw, running the reviewer, the fix-turn link, gathering the report | `crates/noesisd/src/review.rs` |
| Hook | `noesis hook review` (`crates/noesis-cli/src/review_hook.rs`), a `Stop` hook with `asyncRewake` |
| CLI | `noesis eval review [--days N]` (`crates/noesis-cli/src/eval_review.rs`) |

**Deciding metric:** defects that escape to the human. Measured as the share of reviewed turns whose next human prompt corrects the turn, against withheld turns (section 4).
- Secondary metrics: whether the next human turn re-edits the reviewed turn's files, findings per review, the share of woken turns that changed code, review latency and failures.
- **Kill criterion:** if, after 100 turns per arm, reviewed turns are not corrected less often than withheld ones, item 5 is turned off and the reason recorded here.

## 0. What the baseline says

Measured 2026-11-22 over 295 past Claude Code sessions (local transcripts, counts only):

| Question | Result |
|---|---|
| Turns that edited code and were followed by a human prompt | 139 |
| ...whose next prompt reads as a correction (the wording heuristic from memory.md section 6) | 9 (6.5%) |
| Turns without edits followed by a correction | 10 of 448 (2.2%) |

What this means for the design:
- **Turns that edit are where corrections happen**, about three times as often as turns that don't. So only turns with edits are reviewed.
- **The rate is a floor.** The heuristic misses polite corrections ("can you also handle the empty case?"), so the real escape rate is higher. It errs alike in both arms, so the comparison still holds.
- **The sample is small**, so 6.5% is a rough number. The A/B design, not the baseline, decides whether review helps.
- For comparison, the candidates this item was chosen over: repeated check and ship commands (habits, item 3) are 8% of tool calls and about 3% of output tokens; denied tool calls (threat, item 4) are about 1.2% of calls, nearly all already caught by the host's own classifier.

## 1. When a turn is reviewed

At `Stop`, a turn is eligible when all of these hold:
- It edited code (the gate's notion of an edit, including working-tree changes made by scripts).
- The evidence gate is not blocking it. A blocked turn continues; it is reviewed at the stop after its checks pass.
- It has not been claimed by a review already. One review per turn, ever: the claim is a unique row.
- It is not a fix turn: the continuation a review woke. Those are never reviewed, so a review cannot wake a loop.
- The host is Claude Code (it sends `prompt_id`).
- Today's review count is under `daily_limit`.

## 2. How a review runs

[Spike](spikes/review-async-rewake.md), verified on Claude Code 2.1.330:
- A `Stop` hook with `"asyncRewake": true` runs in the background. The turn ends at once; the human is never kept waiting.
- When the hook exits with code 2, Claude Code wakes the session, even when idle, and shows the hook's stderr to the model as a stop-hook message.
- The woken continuation has a new `prompt_id` and `stop_hook_active: true`.
- It appears in the transcript as a `<task-notification>` user entry, which the prompt reader already skips, so it never counts as a human prompt.

So `noesis hook review` sends `review.turn` to noesisd and waits (up to 10 minutes). noesisd:
1. Decides eligibility and claims the turn.
2. Draws the arm: `withheld(session, prompt, withhold_rate)`, the same hash draw memory uses.
3. Runs the reviewer, read-only and in a fresh context, in the turn's repo: `codex exec -s read-only` by default, the other model family from the Claude Code author.
4. The reviewer gets a brief:
   - the human's prompt for the turn and the model's final message, both redacted
   - the files the turn edited
   - the commit the turn started from (`tree_base`), so `git diff <base>` shows the turn's changes whether or not they were committed
   - the instructions: look for defects that would hurt (correctness, silent failures, broken invariants, security), each with a concrete failure scenario; skip style; read the code to confirm; no builds or tests, since the checks already ran.
5. It answers with findings that follow a JSON schema: severity `P0`-`P3`, file, line, summary, failure scenario. Findings that fail validation are dropped and counted.
6. On the **reviewed** arm, findings at or above `wake_at` (`P1` by default) wake the session with a message listing them. The message tells the model to check each against the code, fix the real ones and run checks, and say which ones it rejects and why.
7. On the **withheld** arm the review still runs (`shadow = true`) and its findings are recorded, but the session is not woken. That measures what review would have caught on the turns it was kept from.

A failed or timed-out review is recorded and logged, and the session is not woken. Review is advisory, not a safety path, so a failure loses a review, never a turn. `noesis eval review` reports every failure.

**The fix-turn link.** The next stop in the session with `stop_hook_active: true`, whose first tool call (if any) came after a waking review ended, is that review's fix turn. Its `prompt_id` is recorded on the review and never reviewed.

If the human types a prompt before the review finishes, the wake still arrives and is answered in that later turn. That turn is not linked as a fix turn, because its stop does not have `stop_hook_active`.

## 3. Store

`reviews` in `state.db`, one row per claimed turn:
- id, session, prompt, repo, arm (`reviewed` or `withheld`)
- status: `running`, `done`, `failed`, `timed-out`, `unrun` (withheld with shadow off) or `interrupted` (noesisd stopped mid-review)
- reviewer, files, base commit, started and ended times
- findings (JSON), invalid findings dropped, whether it woke the session, the fix turn's prompt, the error

Rows left `running` when noesisd starts are marked `interrupted`.

## 4. The report: `noesis eval review --days N`

Per arm, counting every claimed turn whatever became of its review, so a failed or timed-out review counts against review (intention to treat):
- turns, and reviews by status
- **next prompt corrected**: the first human prompt at or after the review started, judged by the correction heuristic (memory.md section 6)
- **next turn re-edited**: the next human turn edited a file the reviewed turn edited
- findings by severity, and turns with a finding at or above `wake_at`

Reviewed minus withheld is printed with a 95% Agresti-Caffo interval once both arms have 20 turns, as in the memory report.

Supporting numbers:
- woken turns, and how many of them changed code in their fix turn (a proxy for findings accepted)
- median and longest review time
- reviews skipped by the daily limit

## 5. Config and ablation

```toml
[review]
enabled = true        # the mechanism (inspiration 15)
withhold_rate = 0.5   # half the eligible turns form the withheld arm
shadow = true         # still review withheld turns, without waking
wake_at = "P1"        # P0 only, P1 and above, ...
timeout_secs = 420
daily_limit = 30
reviewer = { kind = "codex" }   # or claude, or command
```

`withhold_rate` is 0.5, not memory's 0.3, because a review is a turn-level decision, so the comparison has fewer units than surfacings and needs balanced arms. Lower it once the comparison is decided.

Install the hook next to the existing `Stop` entry in Claude Code's settings:

```json
"Stop": [{"hooks": [
  {"type": "command", "command": "noesis hook stop", "timeout": 15},
  {"type": "command", "command": "noesis hook review", "asyncRewake": true, "timeout": 600}
]}]
```

## 6. Not yet

- **Codex hosts.** Codex has a `Stop` hook, but `asyncRewake` is a Claude Code feature, so a Codex session could only be reviewed by blocking its stop for minutes. Codex turns are ineligible until that tradeoff is decided.
- **Choosing the reviewer by place.** Inspiration 11.2 routes by a scoreboard; the reviewer is one config value until the report shows where review helps.
- **Precision.** Whether a finding was real is judged only by its effect on the comparison and by whether the fix turn changed code. Sleep could judge findings the way it judges surfacings, once there are enough of them.

## Known risks

- **Latency and cost.** Every eligible turn is reviewed, on both arms, so review costs roughly a reviewer run per turn with edits. `daily_limit` bounds it. The human never waits, but a wake can arrive while they are reading.
- **Wrong findings.** A confident wrong finding could make the model change correct code. The message asks it to check each finding against the code and reject what does not hold, and the re-edit outcome would show the damage.
- **The reviewer sees session content.** The brief holds the prompt and final message, redacted, and the reviewer reads the repo, as the fixer and sleep already do. Nothing leaves the machine except through the configured reviewer.
