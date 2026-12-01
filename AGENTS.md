# AGENTS.md

Guidance for coding agents (including Noesis's own feedback fixers) working in this repo.

## Map

- `docs/inspiration.md`: the numbered ideas (`N.M`). Reference them in commits and PRs.
- `docs/decisions.md`: system decisions D1-D13. `docs/feedback-loop.md`, `docs/prediction-loop.md`, `docs/memory.md`, `docs/review.md`, `docs/intentions.md`: designs for build items 0, 1, 2, 5 and 6. `docs/agent-loop.md`: the Phase 2 loop; `docs/bench.md`: the ablation runner. `docs/spikes/`: what host hook surfaces were verified to do.
- `.vizeng/internals.model.md`: one card per abstraction (role, contract, effects, failures). Cards marked `proposed` are the plan, not code. Read the card before changing a module; keep names and roles consistent with it. If a change alters roles or relationships, update `.vizeng/internals.json` (vizeng) in the same change.
- Crates:
  - `noesis-contracts`: shared data types and the JSON-RPC framing. Data only.
  - `noesis-episodes`: pure episode rules (classification, predictions, the evidence gate, the live gate report, transcript replay, Codex rollout shapes), shared by noesisd and `noesis eval`. No IO.
  - `noesis-memory`: pure place-indexed memory rules (places, globs, verifiers, selection, the withheld draw) and sleep's pure parts (digest, proposal checks, the memory diff, reshaping) and the memory report's arithmetic. No IO.
  - `noesis-review`: pure second-model review rules (eligibility, the fix-turn link, the reviewer's brief and answer, the wake message, the report). No IO.
  - `noesis-intentions`: pure intention rules (`later:` / `done:` / `drop:` lines, cues, which are due, the block, the report). No IO.
  - `noesis-bench`: pure rules for the ablation runner (`docs/bench.md`): which commits make tasks, the prompt, run metrics from transcripts, the report. No IO.
  - `noesis-loop`: noesis's own agent loop (Phase 2 tracer bullet, `docs/agent-loop.md`): the Messages API client, the sandboxed tools, the transcript, the loop. Talks to noesisd only through `noesis-client`.
  - `noesis-client`: the only client of the noesisd Unix socket.
  - `noesis-cli`: the `noesis` binary (hook entry points, `noesis run`, `noesis fb`, `noesis episodes`, `noesis eval false-done`, `noesis eval gate`, `noesis eval memory`, `noesis eval review`, `noesis eval intentions`, `noesis eval harness`, `noesis bench`, `noesis hook review`, `noesis later`, `noesis memory`, `noesis sleep`, `noesis status`).
  - `noesisd`: the daemon. Composition root in `src/main.rs`; feedback loop in `src/feedback/`; memory in `src/memory.rs`, sleep in `src/sleep.rs`, the memory report in `src/memory_report.rs`, review in `src/review.rs`, and intentions in `src/intentions.rs`. Sessions noesisd launches for sleep and review run with `NOESIS_HOOKS=off`.

## Commands

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

- `crates/noesisd/tests/*_e2e.rs` start a real `noesisd` and bind a Unix socket. Sandboxes that forbid binding sockets fail them with `Operation not permitted`; that is the sandbox, not a regression. In that case run `cargo test --workspace --lib --bins` plus `cargo test -p noesis-cli --test hook`, and say in your report that the e2e tests could not run.
- Cargo may be offline in sandboxes (`CARGO_NET_OFFLINE=true`). Do not add dependencies there; if a change needs one, say so in your report instead.

## Rules

- **No silent failures.** No swallowed errors, no defaults that hide a failure. Safety paths fail closed; everything else fails loudly.
- **Effects at the edges.** Gates, Transforms, Routers and Policies are pure. IO lives in Sources, Stores, Adapters, Sinks.
- **Tests first** for behavior changes. Every new mechanism gets an ablation flag (inspiration 15).
- **No literal secrets**, even fake ones, anywhere in the repo. Build test secrets at runtime (see `crates/noesisd/src/redact.rs` tests). The leak gate blocks pushes that contain them.
- **Never name the human's private repositories** (the bench's task sets, anything under their work checkouts) in the repo, commit messages or PRs: no names, paths, layouts or suite commands. Those stay in `~/.noesis/bench/`.
- **Never copy private session content** from a feedback brief into the repo, commit messages or replies. Synthesize minimal fixtures.
- **Do not weaken safety code** (the evidence gate, and once built, `noesis-reflex` and ratchet floors) to satisfy feedback. Flag it instead.
- Docs: no em dashes; use a plain `-`.
- Commit messages: imperative subject, body explains why. No co-author trailers.
