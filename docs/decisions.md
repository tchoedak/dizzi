# System-Level Decisions

Open and proposed decisions for Dizzi's system shape.
Each entry has a status: **Proposed** (recommendation, awaiting sign-off), **Accepted**, or **Open** (no recommendation yet).
Once accepted, each decision moves into its own ADR under `docs/adr/`.

Idea references like `(2.6)` point to [inspiration.md](inspiration.md).

---

## D1. Implementation language - Accepted: Rust

**Recommendation:** Rust for the daemon, CLI and hook adapter.

**Why:**
- **Hook latency.** In Phase 1 (D3) a Dizzi binary runs on every tool call. A static binary that starts in milliseconds fits there; a runtime with a slow cold start adds cost to every action.
- **Correctness for a long-running safety component.** The daemon gates destructive actions (6.1) and owns memory. Exhaustive enums for event and state machines, no null, and explicit error types make silent failures harder to write.
- **Sandboxing.** Phase 2 needs OS sandbox primitives (Seatbelt on macOS, Landlock/seccomp on Linux). Rust has a good story here, and Codex is precedent.
- **Tooling fits.** SQLite (`rusqlite`), TUI (`ratatui`), async I/O (`tokio`) are mature.

**Costs:** slower compiles; thinner LLM SDK coverage. We write our own thin provider layer, which multi-model routing (11.x) needs anyway.

**Alternatives considered:**
- **Go** - close second. Fast startup, simple concurrency, excellent TUI (Bubble Tea). Loses on type-level guarantees (nil, non-exhaustive switches) for the safety-critical core.
- **TypeScript** - largest agent ecosystem and closest to Claude Code. Runtime startup on every hook and weaker guarantees for the daemon.
- **Python** - allowed only for offline eval analysis (`eval/analysis/`), never in the runtime path.

---

## D2. Process shape - Accepted: local daemon + thin clients

Visual: [`.vizeng/system.json`](../.vizeng/system.json) (model view: [`.vizeng/system.model.md`](../.vizeng/system.model.md)).

```
 ┌──────────────┐  ┌───────────────┐  ┌──────────────────────┐
 │ dizzi (CLI) │  │ dizzi tui    │  │ dizzi hook <event>  │  clients
 └──────┬───────┘  └──────┬────────┘  └──────────┬───────────┘
        └─────────────────┼──────────────────────┘
                JSON-RPC 2.0 over Unix socket (+ NDJSON event stream)
                          │
                 ┌────────┴─────────┐
                 │     dizzid      │  per-user daemon
                 │ salience, threat,│
                 │ predictions,     │
                 │ intentions, sleep│
                 │ scheduler, memory│
                 └────────┬─────────┘
                          │
            SQLite (WAL) + append-only episode logs
```

**Why a daemon:** several mechanisms run when no session is active: sleep (3.2), intention triggers on file/git/CI events (5.1, 5.2), default-mode background work (8.4). They need a persistent process with watchers and a scheduler.

**Why thin clients:** the CLI must be first-class for agents as well as humans (compact output, stable exit codes, composable with pipes). The TUI and hook adapter are just other clients of the same API.

**Transport:** Unix domain socket; access control by file permissions. No network listener.

**Failure policy (important):** if a client cannot reach the daemon:
- **Safety paths fail closed.** The fast threat path (6.1) is also compiled into the hook adapter so it works with no daemon. Unreachable daemon + risky action = deny, with a loud message.
- **Everything else fails open, loudly.** Predictions, memory, intentions degrade with a visible warning, never silently.

---

## D3. Phasing: host inside existing harnesses first - Accepted

**Phase 1 - parasitic.** Run inside Claude Code through its hooks (pre/post tool use, user prompt, stop, session start/end, pre-compact) plus an MCP server exposing memory and intention tools. Codex adapters where its extension points allow.
Covers: 2.x (predictions, evidence-gated done via the stop hook), 3.x/4.x (memory, sleep), 5.x (intentions), 6.x (threat), 7.x (habits as scripts).

**Phase 2 - own agent loop.** Build when Phase 1 metrics justify it and the host becomes the limit. Expected limits, to be confirmed in a spike:
- Rendering the workspace header (1.1) instead of an accumulating transcript.
- Gating and rewriting tool output before it reaches the model (8.2, 8.3).
- Forced naps that replace compaction (13.3).
- Running an asymmetric model pair in one loop (11.1).

**Why:** we get ablation data on real work within weeks, and Phase 2 is designed against measured needs rather than guesses.

**Amended 2026-11-24: Phase 2 starts now, as a tracer bullet** ([agent-loop.md](agent-loop.md)). Phase 1 data arrives slowly, about 1 or 2 hooked sessions a day. The spike already shows the host is the limit for 1.1, 8.2, 8.3 and 13.3. So `dizzi run` tests the Phase 2 bet directly, on real tasks side by side with Claude Code. Phase 1 keeps running and measuring.

---

## D4. Storage - Proposed: SQLite + append-only episode logs

- **Episode logs (3.1):** append-only JSONL, one file per session, compressed on rotation. Source of truth for replay and eval (D9).
- **SQLite (WAL):** memories, location index, verifiers, intentions, open loops, caution markers, habit registry, model scoreboard.
- **Location index (4.1):** memories keyed by `(repo_id, path glob | symbol | command pattern)`. `repo_id` derived from the normalized remote URL, falling back to the root path.
- **Cue retrieval (4.2):** SQLite FTS5 first. Embeddings deferred until memory-precision metrics show FTS is the bottleneck.
- **Location on disk:** `~/.dizzi/` by default, so repo knowledge is never accidentally committed. An opt-in, committed `.dizzi/` for team-shared intentions is a later decision.

---

## D5. Model providers - Proposed: provider-agnostic from day one

Built so far (2026-11-24): one provider, the Anthropic Messages API over raw HTTP behind the `Model` trait. Since 2026-12-01 the trait is provider-neutral (`crates/dizzi-loop/src/api.rs`): a request, a `Provider` with per-model `Caps`, an `Effort` each provider maps, and `--model provider:model`; Anthropic's wire format lives in `anthropic.rs`. The conversation keeps the Messages API's block shape, since the transcript, dizzid's readers and byte-exact resume depend on it; other providers translate at their edge. Since 2026-12-01 also any OpenAI-compatible Chat Completions host (`chat.rs`, hosts in `~/.dizzi/providers.toml`, Ollama built in). Since 2026-12-01 also OpenAI through the Responses API (`responses.rs`), stateless, with its encrypted reasoning kept and sent back. Since 2026-12-02 the REPL switches model and effort mid-session (`/model`, `/effort`), recorded in the transcript; the history stays in one shape and each provider sends what its model can take.

- Our own thin provider trait: messages, tools, streaming, token accounting, cost.
- First providers: Anthropic and OpenAI (needed for the asymmetric pair, 11.1).
- Routing is config plus the scoreboard (11.2), never hardcoded model names in logic.

---

## D6. Sandbox and isolation - Proposed

- **Phase 1:** inherit the host harness's sandbox; Dizzi adds the threat layer on top (6.x).
- **Phase 2:** own OS-level sandbox (Seatbelt / Landlock + seccomp) and one git worktree per deliberative thread (9.2).
  - Built 2026-11-24: Seatbelt for `dizzi run`'s `bash`. Writes are allowed only in the workspace, temporary directories and tool caches. Linux refuses to run without `--no-sandbox` until Landlock is built.

---

## D7. Configuration - Proposed: one TOML file

- `~/.dizzi/config.toml` plus an optional per-repo override.
- Every mechanism in inspiration.md has an ablation flag (`[mechanisms] predictions = true`, ...), required for D9.
- Caution ratchet (6.6): settings that lower protections for capital or production can only be changed by a human through the CLI with confirmation, never via tools the agent can call.

---

## D8. Telemetry and privacy - Proposed: local only

- No network telemetry. Metrics are computed and stored locally.
- Episode logs may contain secrets from tool output; they are stored with `0600` permissions and run through redaction before any export.

---

## D9. Evaluation harness - Partly accepted

- **Replay corpus:** past real sessions with known outcomes, converted to Dizzi episodes.
- **Ablation runner:** same task set, one mechanism toggled at a time, results compared on the metric listed for that idea in inspiration.md.
- Lives in-repo under `eval/`; Python allowed for analysis only (D1).

**Amended 2026-11-25: the ablation runner is built** as `dizzi bench` ([bench.md](bench.md)), in Rust like the rest (`dizzi-bench` for the pure rules, the CLI for the effects), not under `eval/`. Its tasks come from the human's repositories' git history with the tests shown to the agent, and its data stays in `~/.dizzi/bench/`, since those repositories are private. The replay corpus is still proposed; `dizzi eval` already replays past sessions for the Phase 1 baselines.

---

## D10. License - Accepted: Apache-2.0

Permissive with an explicit patent grant, the norm for infrastructure tooling.

---

## D11. Naming - Accepted

- Project and binary: **dizzi**. The daemon, dizzid, runs as `dizzi daemon`.
- Public repositories and package registries: **dizzi** (GitHub repo, crates, Homebrew formula).

## D12. Maintainer contact - Accepted

Maintainer contact for security reports and Code of Conduct enforcement: tchoedak@gmail.com. See [SECURITY.md](../SECURITY.md) and [CODE_OF_CONDUCT.md](../CODE_OF_CONDUCT.md).

## D13. Feedback loop - Accepted

Remote: private GitHub repo `dizzi`, made public at first release.
Sequencing: built first, as build item 0. It initially runs over Claude Code transcripts, so every later feature is developed under the loop.

The human annotates episodes (in-session `fb:` prefix, the `dizzi trace` web timeline, the CLI). Each note goes to a headless fixer agent (`codex exec` by default) in its own worktree on branch `feedback/<id>-<slug>`. The agent pushes the branch and replies on the note.
The fixer runs under the installed release, never its own build. Session content stays local, and a leak gate checks every push.
Full design: [feedback-loop.md](feedback-loop.md).

## Open items

- **O1. Name availability.** Resolved by D11.
- **O2. Distribution.** Resolved: [dist](https://github.com/axodotdev/cargo-dist) (`dist-workspace.toml`) builds one archive per target with the single `dizzi` binary on a `v*` tag, plus a shell installer and the `tchoedak/homebrew-tap` formula; `cargo install` still works from source. Linux binaries are static musl. Windows waits for a dizzid transport other than a Unix socket.
- **O3. Scope of "user".** Single-user, local-first is assumed. Team-shared memory/intentions is out of scope until decided.
- **O4. Security contact and Code of Conduct.** Resolved by D12.
- **O5. Hook-surface spike.** Resolved for Claude Code by [spike O5](spikes/o5-hook-surface.md): hooks can carry 2.1-2.6, not output rewriting (8.2, 8.3). Codex has the same hook events but is unverified.
