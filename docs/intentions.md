# Intentions: remembering to do things later (build item 6)

Status: **slice 1 built 2026-11-23**: capture, firing on cues, completion, the withheld arm, the report. Slice 2 (section 7) judges completion for both arms.
Ideas: [inspiration 5.1-5.2](inspiration.md#5-prospective-memory-remembering-to-do-things-later) (intentions as `when <cue> -> then <action>` records evaluated by the harness, on time and event cues), under 15.
Built on item 2: repo identity, places and the withheld draw are memory's.

## Where the code is

| Part | Path |
|---|---|
| Pure rules: parsing `later:` / `done:` / `drop:` lines, cues, which intentions are due, the block, the report | `crates/noesis-intentions` |
| Store (`intentions`, `intention_firings`) | `crates/noesisd/src/store/intentions.rs` |
| Orchestration: capture at `Stop`, firing at session start and on tool calls, completion | `crates/noesisd/src/intentions.rs` |
| CLI | `noesis later add / list / done / drop`, `noesis eval intentions [--days N]` |

**Deciding metric:** fire-and-complete rate. Of intentions that fired, the share completed within 7 days of their first firing, shown against withheld (section 6).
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

In slice 1, a withheld intention can only be closed by the human, since the agent never sees its id. So the comparison is printed but marked unreliable until slice 2.

## 7. Slice 2

- Sleep judges every fired intention in both arms from the sessions after it fired: `done`, `not-done` or `obsolete`. That makes the comparison fair, the way it judges surfacings.
- The open-loop ledger (5.3): count sessions that end with intentions they wrote still open, then decide from that count whether "done" should be blocked on them.

## Config and ablation

```toml
[intentions]
enabled = true          # the mechanism (inspiration 15)
capture = true          # ask for and read `later:` lines
withhold_rate = 0.3     # agent-written only
max_fires = 3
max_per_session = 5
```

## Known risks

- **Noise.** An agent that writes `later:` for every passing thought would fill session starts. That's why there's a cap per session start, expiry after three firings and one line per intention. The report shows how many expire.
- **Stale intentions.** An action that no longer applies fires anyway. The block says how to drop it, and it expires.
- **A withheld intention the human counted on.** Today none survive the session, so withholding 30% of agent-written ones loses nothing compared with now. Anything the human wants for certain goes through `noesis later add`, which is never withheld.
