# Intentions: remembering to do things later (build item 6)

Status: **slices 1 and 2 built**:
- Slice 1 (2026-11-23): capture, firing on cues, completion, the withheld arm, the report.
- Slice 2 (2026-11-24): a read-only judge decides whether each fired intention was done, alike on both arms (section 7).
Ideas: [inspiration 5.1-5.2](inspiration.md#5-prospective-memory-remembering-to-do-things-later) (intentions as `when <cue> -> then <action>` records evaluated by the harness, on time and event cues), under 15.
Built on item 2: repo identity, places and the withheld draw are memory's.

## Where the code is

| Part | Path |
|---|---|
| Pure rules: parsing `later:` / `done:` / `drop:` lines, cues, which intentions are due, the block, the report, the judge's brief and answer | `crates/noesis-intentions` |
| Store (`intentions`, `intention_firings`, `intention_judge_runs`) | `crates/noesisd/src/store/intentions.rs` |
| Orchestration: capture at `Stop`, firing at session start and on tool calls, completion, the judge and its idle scheduler | `crates/noesisd/src/intentions.rs`; the read-only launch in `crates/noesisd/src/feedback/fixer.rs` |
| CLI | `noesis later add / list / done / drop / judge [--dry-run]`, `noesis eval intentions [--days N]` |

**Deciding metric:** fire-and-complete rate. Of agent intentions that fired at least 8 days ago, the share the judge found done within those 8 days, shown against withheld (sections 6 and 7).
- Secondary: time from creation to done, the share dropped or expired, and firings per intention.
- **Kill criterion:** if, after 60 agent-written intentions per arm, shown intentions are completed no more often than withheld ones, item 6 is turned off and the reason recorded here.

## 0. What the baseline says

Measured 2026-11-23 over 270 past Claude Code sessions (local transcripts, counts only):

| Question | Result |
|---|---|
| Turns whose final message defers work ("still open", "follow-up", "not verified", "next steps", ...) | 120 of 741 (16%) |
| Sessions whose last message defers work | 24 of 270 (9%) |
| Back-to-back session pairs in a project where the next session opens by resuming ("continue", "where were we", "what's next", ...) | 2 of 233 (1%) |
| ...of those, after a session that ended deferring work | 0 of 19 |

What this means for the design:
- **Deferral is common and resumption is almost never explicit.** Whatever was deferred either reaches the next session through the human's memory, or not at all. In the session that built items 4 and 5, two open items (a stale memory to fix, and a gate eval to run after 2026-12-03) survived only because the agent's context summary happened to carry them.
- **The agent already writes the deferral.** So capture asks it for one machine-readable line, the way `predict:` works, rather than inferring intentions from prose.
- **Limits:**
  - The phrases are a heuristic: some deferrals are rhetorical, and some real ones are worded otherwise.
  - Resumption by wording undercounts. A human may resume by simply asking for the work.
  - Nothing here shows that a deferred item mattered. The withheld arm measures that.

## 1. What an intention is

One action to take later, in one repo, with one cue:

| Cue | Written | Fires |
|---|---|---|
| next session | `later: <action>` | at the start of the next session in the repo, not in the session that wrote it |
| a date | `later on 2026-12-03: <action>` | at the start of the first session in the repo on or after that date (UTC) |
| a place | `later at path:docs/*.md: <action>` | on a tool call that walks into the place (memory's place syntax: `path:<glob>` or `cmd:<prefix>`), in any session after it was written |

Fields: id (`i-xxxxxx`), repo, cue, text (at most 280 characters, no secret), source (`agent` or `human`), arm, state (`open`, `done`, `dropped`, `expired`), the session that wrote it, times, the reason it was dropped, firings.

## 2. Capture

- **The agent.** At session start, noesis asks: when you leave work for later, write a line `later: <action>`, with `on <date>` or `at <place>` when it has a cue. At `Stop`, noesis reads the turn's final message and records each such line in the session's repo.
  - Lines inside code fences are skipped, so examples are not captured.
  - Within a repo, an open intention with the same text (case and spacing ignored) is not added twice. A gate-blocked turn repeats its final message.
- **The human.** `noesis later add [--on DATE | --at PLACE] "<action>"` in the repo. These are checked like memories: the place must parse, the text must be at most 280 characters with no secret.

## 3. Firing

- **At session start**, intentions in the repo that are due fire: next-session ones written by another session, and dated ones whose date has come. Place intentions fire on the tool calls that walk into their place.
- Each intention fires at most once per session, and at most `max_per_session` fire at a session start, oldest first.
- A shown intention comes as a context block naming its id, cue and age, with how to close it.
- An intention that has fired `max_fires` times (3 by default) without being closed is `expired`, so an ignored one stops nagging. Withheld firings count, so the arms stay alike.

## 4. Completion

- The agent writes `done: i-xxxxxx` or `drop: i-xxxxxx <why>` on its own line, read at `Stop` the way `later:` lines are read.
- The human runs `noesis later done ID` or `noesis later drop ID --why "..."`.
- An unknown or already-closed id is logged and ignored, never an error for the turn.

## 5. The withheld arm

- An agent-written intention's arm is drawn once, at creation: `withheld(repo, text, withhold_rate)`, the hash draw memory uses. A withheld intention fires and its firings are recorded, but it is never shown.
  - The draw is per intention, not per firing, because the outcome (was it done?) belongs to the intention.
- **Human-written intentions are never withheld.** The human asked for that reminder explicitly. They are reported separately and stay out of the comparison.

## 6. The report: `noesis eval intentions --days N`

Over intentions created in the window, per arm (shown and withheld agent intentions, and human ones):
- created, fired, and by state
- done within 7 days of first firing, as a share of those that fired
- median days from creation to done

- matured (first fired at least 8 days ago), and of those, judged done: **the comparison**, shown minus withheld with a 95% interval once both arms have 20 matured intentions
- judge runs, and runs with a failure

The done / dropped / expired counts also include the agent's own `done:` lines. Only shown intentions can have those, so they stay out of the comparison.

## 7. The judge (slice 2)

A withheld intention is never shown, so the agent cannot close it. Its outcome has to be judged from outside, the same way for both arms:
- **When.** noesisd checks every 5 minutes. The judge runs once the machine has been idle for 30 minutes, at most once in 20 hours, and only when something waits to be judged.
- **What it judges.** Every fired intention, in both arms and from both sources, until 8 days after it first fired, unless it has been judged `done` or `obsolete`. Intentions already closed by a `done:` line are judged too, so the shown arm gets no extra signal.
- **How.** One read-only run per repo (Codex by default), separate from memory's sleep. It gets:
  - the intentions, with when each was written and first due
  - the human's prompts in that repo since then, redacted

  It is told to check `git log` since that date, the diff, status and the files concerned. It never sees an intention's arm or source.
- **Verdicts:** `done`, `not-done` (judged again next run, within the window) or `obsolete`. `done` closes an open or expired intention, and `obsolete` drops it. Judgments of intentions it was not asked about, repeats and unknown values are dropped and reported.
- **Failures.** A failed or timed-out run is logged and counted in the report, and the other repos still run.
- **Limits:**
  - Work that leaves no trace in the repo or the prompts, such as a settings change outside it, is judged `not-done`, on both arms alike.
  - An intention created before slice 2 has no recorded repo root. It gets one the next time it fires, and until then it is judged only if another intention in its repo has one.

Not built: the open-loop ledger (5.3). It would count sessions that end with intentions they wrote still open, and then decide from that count whether "done" should be blocked on them.

## Config and ablation

```toml
[intentions]
enabled = true          # the mechanism (inspiration 15)
capture = true          # ask for and read `later:` lines
withhold_rate = 0.3     # agent-written only
max_fires = 3
max_per_session = 5
judge = true            # section 7
judge_idle_minutes = 30
judge_every_hours = 20
judge_timeout_secs = 600
judge_agent = { kind = "codex" }   # or claude, or command
```

## Known risks

- **Noise.** An agent that writes `later:` for every passing thought would fill session starts. That's why there's a cap per session start, expiry after three firings and one line per intention. The report shows how many expire.
- **Stale intentions.** An action that no longer applies fires anyway. The block says how to drop it, and it expires.
- **A withheld intention the human counted on.** Today none survive the session, so withholding 30% of agent-written ones loses nothing compared with now. Anything the human wants for certain goes through `noesis later add`, which is never withheld.
