# AGENTS.md

Guidance for coding agents (including Dizzi's own feedback fixers) working in this repo.

## Map

- `docs/inspiration.md`: the numbered ideas (`N.M`). Reference them in commits and PRs.
- `docs/decisions.md`: system decisions D1-D13. `docs/feedback-loop.md`, `docs/prediction-loop.md`, `docs/memory.md`, `docs/review.md`, `docs/intentions.md`: designs for build items 0, 1, 2, 5 and 6. `docs/agent-loop.md`: the Phase 2 loop; `docs/bench.md`: the ablation runner. `docs/hooks.md`: wiring dizzi into Claude Code and Codex. `docs/failover.md`: going on with a fallback model when usage runs out (`/failover`); `docs/failover-setup.md`: the setup wizard (`/failover setup`, `crates/dizzi-cli/src/failover_wizard.rs` and `failover_term.rs`). `docs/subscriptions.md`: running dizzi on a Claude or ChatGPT plan (proposed). `benchmarks/`: Terminal-Bench 4.1 and SWE-Atlas QnA through Harbor (`benchmarks/README.md`), with its Python adapter in `benchmarks/harbor/`. `docs/spikes/`: what host hook surfaces were verified to do.
- `scripts/demo/demo.sh`: records a real `dizzi run` session in a pseudo-terminal and renders `docs/assets/` (the README's GIF and the stills in docs/agent-loop.md). Rerun it after a change to what the REPL draws.
- `.vizeng/internals.model.md`: one card per abstraction (role, contract, effects, failures). Cards marked `proposed` are the plan, not code. Read the card before changing a module; keep names and roles consistent with it. If a change alters roles or relationships, update `.vizeng/internals.json` (vizeng) in the same change.
- Crates:
  - `dizzi-contracts`: shared data types and the JSON-RPC framing. Data only.
  - `dizzi-episodes`: pure episode rules (classification, predictions, the evidence gate, the live gate report, transcript replay, Codex rollout shapes), shared by dizzid and `dizzi eval`. No IO.
  - `dizzi-memory`: pure place-indexed memory rules (places, globs, verifiers, selection, the withheld draw) and sleep's pure parts (digest, proposal checks, the memory diff, reshaping) and the memory report's arithmetic. No IO.
  - `dizzi-review`: pure second-model review rules (eligibility, the fix-turn link, the reviewer's brief and answer, the wake message, the report). No IO.
  - `dizzi-intentions`: pure intention rules (`later:` / `done:` / `drop:` lines, cues, which are due, the block, the report). No IO.
  - `dizzi-bench`: pure rules for the ablation runner (`docs/bench.md`): which commits make tasks, the prompt, run metrics from transcripts, the report. No IO.
  - `dizzi-loop`: dizzi's own agent loop (Phase 2 tracer bullet, `docs/agent-loop.md`): the provider-neutral model layer and its providers (Anthropic, OpenAI's Responses API, and Chat Completions hosts such as Ollama), the sandboxed tools, MCP (`src/mcp/`: the client, OAuth, `mcp.toml` and the import rules), the guided provider setup's rules (`src/setup.rs`; keys and tables are saved by `src/providers.rs`), the ChatGPT plan sign-in (`src/chatgpt.rs`, docs/subscriptions.md), failover's rules and `failover.toml` (`src/failover.rs`), the transcript, the loop. Talks to dizzid only through `dizzi-client`.
  - `dizzi-client`: the only client of the dizzid Unix socket.
  - `dizzi-cli`: the `dizzi` package and its one binary: `dizzi daemon` runs dizzid (the dizzid library), which commands and hooks start when it is down or from an older release (`src/autostart.rs`, off with `DIZZI_AUTOSTART=off` and `DIZZI_DAEMON_REPLACE=off`), and the rest (hook entry points, `dizzi run`, `dizzi fb`, `dizzi episodes`, `dizzi eval false-done`, `dizzi eval gate`, `dizzi eval memory`, `dizzi eval review`, `dizzi eval intentions`, `dizzi eval harness`, `dizzi bench`, `dizzi hook review`, `dizzi later`, `dizzi mcp`, `dizzi providers` (the provider guide, `src/guide.rs` and `src/guide_term.rs`, also opened by `/providers` and on a first run), `dizzi memory`, `dizzi sleep`, `dizzi status`).
  - `dizzid`: the daemon's library. Composition root in `src/entry.rs`; feedback loop in `src/feedback/`; memory in `src/memory.rs`, sleep in `src/sleep.rs`, the memory report in `src/memory_report.rs`, review in `src/review.rs`, and intentions in `src/intentions.rs`. Sessions dizzid launches for sleep and review run with `DIZZI_HOOKS=off`.

## Commands

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

- `crates/dizzi-cli/tests/*_e2e.rs` start a real dizzid (`dizzi daemon`) and bind a Unix socket. Sandboxes that forbid binding sockets fail them with `Operation not permitted`; that is the sandbox, not a regression. In that case run `cargo test --workspace --lib --bins` plus `cargo test -p dizzi --test hook` (the `dizzi-cli` crate's package is named `dizzi`), and say in your report that the e2e tests could not run.
- Cargo may be offline in sandboxes (`CARGO_NET_OFFLINE=true`). Do not add dependencies there; if a change needs one, say so in your report instead.

## Rules

- **No silent failures.** No swallowed errors, no defaults that hide a failure. Safety paths fail closed; everything else fails loudly.
- **Effects at the edges.** Gates, Transforms, Routers and Policies are pure. IO lives in Sources, Stores, Adapters, Sinks.
- **Tests first** for behavior changes. Every new mechanism gets an ablation flag (inspiration 15).
- **No literal secrets**, even fake ones, anywhere in the repo. Build test secrets at runtime (see `crates/dizzid/src/redact.rs` tests). The leak gate blocks pushes that contain them.
- **Never name the human's private repositories** (the bench's task sets, anything under their work checkouts) in the repo, commit messages or PRs: no names, paths, layouts or suite commands. Those stay in `~/.dizzi/bench/`.
- **Never copy private session content** from a feedback brief into the repo, commit messages or replies. Synthesize minimal fixtures.
- **Do not weaken safety code** (the evidence gate, and once built, `dizzi-reflex` and ratchet floors) to satisfy feedback. Flag it instead.
- Docs: no em dashes; use a plain `-`.
- Commit messages: imperative subject, body explains why. No co-author trailers.
