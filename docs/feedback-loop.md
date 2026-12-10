# Feedback Loop: annotate the harness, an agent improves it

Status: **Accepted** (decision D13). Build item 0.
Idea reference: [inspiration 18](inspiration.md#18-teaching-signal-human-feedback).

While using Dizzi, the human should be able to do the equivalent of right-clicking on *what just happened* (an event, an action, an output) and leaving a comment.
That comment goes to a coding agent that works on `~/projects/dizzi` in its own worktree and branch, tries to improve Dizzi, pushes the branch, and replies on the comment.

Inspired by [annotate-anything](https://github.com/dylan-murray/annotate-anything): you place a note, send it, the agent marks it working and then resolved, and its reply appears on the note.
The difference is what gets annotated. Here it is **harness behavior** (episodes), not a web page.

---

## 1. The thing being annotated: episodes

Every event already has an ID in the episode log (inspiration 3.1, `EpisodeLogStore`).
A feedback note is anchored to one or more episode IDs, never to free text alone.
So "what just happened" is always concrete: the tool call, its input and output, the prediction against the observation, the verdict, and the memories recalled.

**Before dizzid exists**, the event source is Claude Code's own session transcripts. The anchor is the transcript entry UUID. The loop can be dogfooded from day one and then switches to episode IDs with no change to the UX.

## 2. Capture surfaces

All four produce the same `FeedbackNoteContract`: comment, anchors, surrounding window, session metadata, and Dizzi version and config flags.

| Surface | Gesture | Default anchor |
|---|---|---|
| **In-session prefix** | Type `fb: <comment>` as a prompt. The prompt hook records it and blocks it from reaching the model, so it costs no turn. | The last turn's episodes. `fb:^3 ...` points 3 events back. |
| **Trace viewer** (`dizzi trace`) | A local, live web timeline of the session. Right-click an event card, or select text inside an output, then comment. | The clicked event or selected span. |
| **CLI** | `dizzi fb "<comment>" [--last N \| --episode <id>]` | As specified. |
| **TUI** (Phase 2) | A keybinding on the selected event. | The selected event. |

The trace viewer is the "something visual to annotate":
- Each episode is a card showing the action, the verdict, prediction against observation, and recalled memories.
- Notes change color by status, like annotate-anything: sent, working, resolved.
- A resolved note shows the agent's reply and links to its branch.
- It is a separate process that serves `127.0.0.1` with a token, like vizeng. dizzid itself still opens no network listener (D2).
- **Spike:** check whether annotate-anything can be embedded in the trace viewer as-is. Each card would carry `data-episode-id`. That only works if its captured "element" includes those attributes; otherwise we build the small annotation layer ourselves.

**Verified 2026-11-17** with a `UserPromptSubmit` hook under `claude -p`:
- **Blocking works.** Returning `{"decision":"block"}` for an `fb:` prompt stops it before the model: 0 turns, $0 cost, and the reason is shown to the user.
- **Pass-through works.** A normal prompt still runs (1 turn, correct reply).
- **The hook receives** `session_id`, `transcript_path`, `prompt_id` and `cwd`. `transcript_path` exists, so the last-turn anchors are read straight from the transcript.
- **Not yet checked:** how the block message renders in the interactive TUI.

## 3. Dispatch

```
note ──► FeedbackStore (status: new)
          │ debounce ~2 min: notes from the same moment are grouped
          ▼
   FeedbackDispatchOrchestrator
     1. dedupe against open feedback branches
     2. build brief: comment + anchored episodes + ±K events, redacted
     3. git worktree add ~/.dizzi/worktrees/fb-<id>  -b feedback/<id>-<slug>  origin/main
     4. run fixer agent headless in that worktree with the brief
     5. BundleLeakGate on the diff, then push branch (+ draft PR)
     6. status + reply back onto the note
```

- **Fixer agent:** `codex exec` by default, `claude -p` configurable. Rationale: this is non-interactive background work.
- **Concurrency:** at most N fixer runs at once, one worktree each. Each run has a token, time and money budget (inspiration 13.1).
- **Status protocol:** the fixer reports with `dizzi fb status <id> working|resolved|wontfix|needs-human --reply "..." --branch ...`, mirroring annotate-anything's `status` command.

## 4. The fixer session protocol

The brief points the fixer at `docs/inspiration.md`, `docs/decisions.md` and `.vizeng/internals.model.md`, and tells it to:

1. **Locate:** map the feedback to idea numbers and abstractions (e.g. "6.3, `CautionMarkerStore`").
2. **Reproduce:** build a replay fixture from the anchored episodes and show the behavior. If it cannot be reproduced, reply with what it tried and stop.
3. **Classify:** bug, mechanism tuning, design question, or no change.
   - A design question becomes a `note` on the vizeng diagram or a doc proposal, not code.
4. **Look wider:** search open notes and past feedback for the same pattern. Fix the class of problem, not just the instance.
5. **Implement:** tests first, an ablation flag for any new mechanism, and lint and tests clean.
6. **Ship:** commit, push the branch, open a draft PR, and reply on the note with what changed, the commands run, and the branch link.

Fixer sessions are episodes themselves, tagged `origin=feedback/<id>`, so the fixer can be annotated too.

## 5. Guardrails

- **No self-modification at runtime.** The fixer session runs under the *installed* Dizzi release, never the build in its worktree. A change only takes effect after a human merges it and reinstalls.
- **Safety code is flagged.** Diffs that touch `dizzi-reflex` or ratchet floors (6.6) get a `safety` label and a call-out in the reply. Nothing auto-merges.
- **Private session content never leaves the machine.**
  - Episodes can contain code and secrets from other repos.
  - The brief lives in `~/.dizzi/feedback/<id>/`, outside the worktree.
  - Fixtures that get committed must be synthesized or scrubbed.
  - `SecretRedactionTransform` runs before the brief is built.
  - `BundleLeakGate` blocks a push if the diff contains verbatim spans from the brief longer than a threshold, or if it matches the secret patterns.
- **Failures are loud.** A fixer crash, timeout or failed push sets the note to `needs-human` with the reason. A note is never left looking "working" forever.

## 6. Later: consolidating feedback

The sleep job (3.4 recombination) also clusters resolved and open notes into themes, such as "five notes this week about over-asking in low-stakes repos". It proposes a mechanism change or a new ablation, the same way it treats episodes.

## Configuration

`~/.dizzi/config.toml`. Every key is optional; unknown keys are an error.

```toml
repo = "/Users/you/projects/dizzi"   # the dizzi checkout the fixer works on; unset, the fixer is off and notes wait
base_branch = "main"
debounce_secs = 120                   # group notes left close together
push = true                           # push to `origin` (needs the remote)
draft_pr = true                       # open a draft PR with `gh`
fixer_timeout_secs = 1800
# worktrees_dir = "~/.dizzi/worktrees"

[fixer]
kind = "auto"         # "auto" (default: codex, else claude, else dizzi), "codex", "claude", "dizzi", or "command"
# model = "..."
# argv = ["/path/to/script"]   # kind = "command": gets DIZZI_BRIEF, DIZZI_RESULT, DIZZI_NOTE_ID
```

The fixer reports back by writing `.dizzi-fixer/result.json` in its worktree: `{"status": "resolved" | "wontfix" | "needs-human", "reply": "..."}`. Dispatch then checks the result:
- `resolved` must come with commits.
- Uncommitted changes, a missing result, a timeout or a leak-gate hit all become `needs-human`.

## Decided

- **Remote:** private GitHub repo `dizzi`; made public at first release.
- **Sequencing:** build item 0, before the prediction loop.
  - First slice: the `fb:` prefix and the CLI, plus dispatch over Claude Code transcripts.
  - The trace viewer follows once episodes exist.
