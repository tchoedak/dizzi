# Failover when a provider's usage runs out

Status: **built 2026-12-12** for `dizzi run`, as section "As built" says. Question it answers: when a model's usage is exhausted, should dizzi switch to another model or provider on its own, and if so, on by default or behind a toggle? Answer: off by default; writing the fallback chain (`/failover add`) is what turns it on.

## What other harnesses do

Researched from memory, not from live docs (no web access in the session that wrote this). Each line needs checking against current docs before anything is built on it.

| Harness | On exhausted usage | Kind |
|---|---|---|
| Claude Code (Max plans) | Default model setting drops from Opus to Sonnet past a usage share; at the plan limit it stops and shows the reset time. Paying past the limit ("extra usage") is opt-in. `--fallback-model` (print mode) covers overload, not quota. | Same vendor, same billing, default on |
| Codex CLI (ChatGPT plans) | Stops at the limit with the reset time; has nudged toward a smaller model when close to the limit. Never falls back to an API key. | Same vendor, prompt |
| Gemini CLI | Dropped from Pro to Flash on quota or slow responses, by default; users objected to the silent quality drop and it became more visible. | Same vendor, default on |
| GitHub Copilot | Out of premium requests, falls back to the included base model; paid overage is opt-in. | Same vendor, default on |
| Cursor | Past included usage, usage-based pricing only if enabled with a spend cap. | Billing, opt-in |
| Aider, Cline, Roo, OpenCode | No automatic switch; the user picks another model or profile. | Manual |
| OpenRouter, LiteLLM | Ordered fallback lists, cooldowns, context-window fallbacks, all configured explicitly. | Gateway, opt-in |

The pattern: harnesses downgrade automatically only inside one vendor and one bill. Nobody switches vendor or moves onto metered billing without the user having said so. Cross-vendor failover exists, but in gateways the user configured.

## What dizzi already has

- Mid-session switching: `/model` switches from the next request, refuses a switch it cannot make (no key, effort the target lacks), and records it in the transcript; resume replays it (`docs/agent-loop.md`).
- One history shape for every provider; `history::portable` drops what the target cannot take (turn-scoped system messages, web tool blocks). Anthropic thinking signatures and OpenAI encrypted reasoning do not cross.
- Retries in `crates/dizzi-loop/src/http.rs`: 429, 408, 409 and 5xx, three attempts, `retry-after` capped at 60 s. It does not tell a rate limit (seconds) from an exhausted quota (hours, or until someone pays).

So failover is `/model` triggered by an error class instead of a typed command. The switch is built; what is missing is classification and policy.

## Prerequisite: classify the error (built)

Before this change an exhausted quota was retried as a rate limit, then failed:

- OpenAI `insufficient_quota` comes as a 429 and is retried 3 times before the turn fails.
- The ChatGPT plan route's `usage_limit_exceeded` (429) must not be retried (`docs/subscriptions.md` on `explore/subscription-auth`).
- Anthropic's low credit balance is a 400 and already fails at once, but its message is not shown as "out of credit".
- A `retry-after` above 60 s is cut to 60 and retried early, wasting the attempts.

Add a `StreamError` kind (or a variant beside `retryable`): `Transient`, `Exhausted { resets_at: Option<time> }`, `Fatal`. `Exhausted` is never retried and its message says when it resets and where to check. This is worth doing even if failover is never built.

## The costs of switching, specific to dizzi

1. **Money.** Subscription to API key, or a free local model to a paid host, is a new bill. A silent move onto metered billing is the silent failure AGENTS.md forbids. Never automatic.
2. **Data.** A second vendor receives the repo context. The user picked one vendor for this session; D8 (local only) shows how much that choice matters here.
3. **Review decorrelation (11.1).** Review works because the reviewer is another family. A Claude author that fails over to OpenAI is reviewed by its own family, and review quietly stops catching what it exists to catch.
4. **Calibration and routing (2.7, 11.2).** Predictions and outcomes are scored per model. Unrecorded switches mix two models' scores. The transcript record covers this only if every reader keys on the model of each request, not the session's first.
5. **Bench validity (`docs/bench.md`).** An arm that fails over mid-run is no longer that arm. Failover must be off under `dizzi bench`, or the run must be marked invalid.
6. **Quality mid-plan.** The new model inherits another model's half-finished plan, without its reasoning (signatures and encrypted reasoning do not cross). That is the false-done risk dizzi exists to catch, now more likely.
7. **Context and cache.** The prompt cache is lost: the whole history is billed at input rates on the next request. A target with a smaller window may not fit the history at all.
8. **Effort and tools.** Effort levels and web tools differ; the switch has to refuse or map them, as `/model` already does.

## The case for automatic

- Unattended runs (overnight, `dizzi run -p`, bench-like loops) should not die at 02:00 with hours of budget left on another provider.
- Inside one vendor and one bill (a larger model's quota gone, a smaller one still open), most of the costs above vanish: same data processor, same family, no new money. The others do it by default for this reason.

## As built

Off by default; the chain is the consent. Built on the switch `/model` already makes.

- **Errors** (`crates/dizzi-loop/src/failover.rs`, `exhausted`; used by `http.rs`, `sse.rs`, `responses.rs`). Spent usage is a `failover::Exhausted` error, sent once and never retried: a 402; an error whose code or type is `insufficient_quota`, `usage_limit_exceeded` or `billing_error`, in the HTTP body or mid-stream; Anthropic's 400 "credit balance is too low"; a 429 whose `retry-after` is over 60 s. Other errors are retried or not as before.
- **The chain** is `~/.dizzi/failover.toml`, read when usage runs out, so an edit applies to running sessions at once. A file that does not read stops `dizzi run` at start (fix it, or `--no-failover`) and, if it breaks mid-session, stops the turn: never an empty chain.

  ```toml
  [[fallback]]
  model = "openai:gpt-5.5"
  metered = true      # may move a free session onto metered billing
  context = 400000    # the model's window
  ```

- **`/failover`** in a session: alone, lists the chain, where it lives, the reviewer's family and what ran out this session. `/failover add provider:model [metered] [context=N]` appends (refused when the provider cannot be built, as `/model` refuses it, or the model is listed already); `remove N` or `remove provider:model`; `clear`. Every edit writes the file. Order is the order added. `/failover setup` opens the setup wizard (docs/failover-setup.md), which the run-out stop also offers at a terminal; it appends in place, keeping the file's comments.
- **On spent usage** (`Agent::request`): the model that ran out joins the session's "ran out" list, and the first fallback that passes `failover::pick` gets the same request. The switch is recorded as a `dizzi_settings` entry with `"reason": "failover: <model> ran out of usage"` (so a resume comes back on the fallback), and said on its own line with any fallbacks skipped and why. The session stays on it; `/model` switches back. A fallback that runs out too fails over to the next.
- **Checks** (`failover::refusal`), none of which config turns off:
  - not the model that ran out, nor one that ran out earlier this session;
  - the provider can be built (a key) and has a level for the session's effort;
  - not onto metered billing from a free (a model on this machine) or plan (`chatgpt`) session without `metered` on the entry; a price that cannot be read counts as metered;
  - not the reviewer's family while review is on (`--no-review` or `[review] enabled = false` is off). The reviewer is resolved as dizzid will: `[review.reviewer]`, `auto` by what is on PATH, dizzi's own agent without a model on the last model used (`last.json`). A family that cannot be told (a `command` reviewer, a config that does not read) refuses every fallback, and `/failover` says why;
  - the session's context fits the entry's `context`, when it declares one. Without it there is no check, and a request too large for the model is refused by its provider, loudly.
- **When none passes**, the turn stops with what ran out and each fallback's reason; with no chain, with how to set one (`/failover add`) and how to switch now (`/model`, `--model`). `dizzi run -p` exits 1.
- **Ablation**: `--no-failover`. Sessions dizzid launches (review, sleep, feedback fixes) run with it: they stay on the model they were given. `dizzi bench` runs each task in a fresh `DIZZI_HOME`, which has no `failover.toml`, so a bench arm never fails over.

### Differences from the proposal

- `--no-failover` instead of `DIZZI_FAILOVER=off`: every other ablation of `dizzi run` is a flag.
- Billing has three classes: free (a model on this machine), plan (the ChatGPT plan provider, `chatgpt`) and metered. Moving onto metered from a free or plan session needs `metered` on the entry; that covers the proposal's "never fall back to an API key" for plans. `chatgpt` is the OpenAI family, and the plan's own limit (`subscription_sharing_usage_limit_exceeded`) is spent usage, in the plan's words.
- The context check needs the window declared on the entry: dizzi knows no model's window.
- Family is read from the provider (Anthropic, OpenAI) or, for a host, the model's name (`claude...`, `anthropic/...`, `gpt...`, `openai/...`, `codex...`, `o<digit>...`); anything else is its own family.

### Checked

- Unit tests: classification, the file, `/failover add` arguments, families, `pick`'s every check, the agent failing over mid-turn and resuming there, the turn stopping with each reason, `/failover` editing the file, the reviewer's family from dizzid's config.
- End to end (2026-12-12): `dizzi run` against two local Chat Completions hosts, one answering 429 `insufficient_quota`. With no chain, `-p` sent one request, printed the stop and exited 1. In the REPL, `/failover add fresh:m` wrote the file, and the next prompt sent one request to the spent host, said the failover, and was answered by the fallback. `/failover` then listed the model that ran out. `--resume` came back on the fallback.
- Recorded (2026-12-12) with a real fallback: a session on a spent host set up `ollama:qwen3:4b` with `/failover add` and asked for the README demo's fix; the first request ran out, the fallback fixed the test and the receipt read verified. The recording is not kept in the repo.

## Open questions

1. ~~Do dizzid's readers key on each request's model, or the session's first?~~ Checked 2026-12-12: dizzid records no model at all (no contract has a model field; per-model calibration, 2.7, is not built), so nothing can be misattributed. `dizzi run`'s cost (`Agent.spent`, rebuilt on resume) and `dizzi eval harness` take each response's model. `dizzi bench`'s `transcript_metrics` keeps only the last response's model, but bench homes have no chain, so a run never fails over. When calibration is built, it must key on each request's model.
2. Do ChatGPT plan limits apply per model or per plan? Only per model makes a same-vendor default useful.
3. ~~Should dizzid's own sessions fail over?~~ No: they run with `--no-failover`.
