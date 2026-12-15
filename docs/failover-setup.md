# Failover setup: the recommendation and the derivation

Status: **decided 2026-12-14; built 2026-12-14** except the edit screen (mockup B). The ranking rules and the derivation are `crates/dizzi-loop/src/failover_setup.rs`; the wizard is `crates/dizzi-cli/src/failover_wizard.rs` (pure) and `failover_term.rs` (the probe, the scan, the terminal); appends go through `failover::append`. See "As built" at the end. This holds the two algorithms the setup-wizard mockups (docs/mockups/failover/) deliberately left open: the ★ on a picker row, and "Set up a chain for me". Build order is mockup order: the specific-model wizard (A) first, the derivation (C) second; both behind the ablation flag the mockups state.

## What dizzi can read today

Everything below uses only what already exists:

- Configured providers and keys: `providers.toml`, `~/.dizzi/*-key`, env keys (`crates/dizzi-loop/src/setup.rs`, `providers.rs`).
- A provider's model list, fetched with its key at no token cost (the provider guide already does this when it checks a key). Ollama's pulled models come from the server.
- Billing class per model: free (a model on this machine), plan (`chatgpt`), metered; an unreadable price counts as metered (`failover.rs`).
- The reviewer's family, resolved as dizzid resolves it: `[review.reviewer]`, `auto` by PATH, or the last model (`last.json`).
- The session: model, effort, billing, context, what ran out.
- Past usage: transcripts at `~/.dizzi/sessions/*.jsonl`, one model recorded per response (the format `dizzi eval harness` already keys on).

No new file formats, no network calls beyond the no-cost model lists, no telemetry, no model in the loop. Both algorithms are deterministic: the same home and probe produce the same answer, every entry carries its reason, and a run can be checked by rereading it.

## The one rule: the costs list, left to right

docs/failover.md lists the costs of switching: money, data, review decorrelation (11.1), calibration (2.7, 11.2), quality, context and cache, effort and tools. Two facts reshape that list for a run-out (decision 7, 2026-12-15): usage runs out per account, so a model on the bill that just ran out has most likely run out with it; and a model on this machine is the weakest fallback for real work, so cloud usage is spent before any local model. The order, best first:

1. Another account, no new kind of bill (a plan session onto another plan; a metered session onto another metered vendor). Data goes to a new processor; no consent is needed.
2. Same vendor, same bill (the plan's smaller model; another model on the same key). Likely spent with what ran out, but trying it costs one refused request and no money, so it comes before any new bill.
3. Same vendor, a new bill (needs the `metered` consent; same processor and family).
4. Another vendor, a new bill (a new bill and a new processor; always consented).
5. A model on this machine (no bill, the data stays here, D8): always last, whatever its family. Since #96 that means a local model only: Ollama's cloud models are priced, never free.

Moving vendor or onto metered billing still needs the user saying so: the consents are asked per entry whatever the rank. It is a preference order, not a policy: the built checks (`failover::refusal`) still refuse what they refuse, and consent is asked per entry by the wizard whatever the rank.

## ★ for the source (which model is the chain for)

The row dizzi marks, in order:

1. The model that ran out, when the wizard opened from the run-out stop: that is the source the chain is for.
2. Otherwise the home's most-started model: the first model of each session, counted over sessions started in the last 30 days. "Starts a session" is the right quantity because the source question is which model you run, and a resume keeps the model it failed over to - the first model is the one the session chose.
3. A tie is broken by `last.json` (the last model used), then by the provider's own order.

If the sessions cannot be read (see below), the list falls back to the provider's own order and the footer says so - the mockup already promises this.

## ★ for the follower (what follows it)

The first candidate in the costs order above that passes every built check (`failover::refusal` against a session shaped like this one) once the `metered` consent the wizard asks next is given, as the derivation judges it; otherwise a metered cloud model would lose the ★ to a local one. Ties are broken by declared context fit (known windows that fit the session's context win), then by out-price (cheaper wins, where the price is known), then by name. The ★ is only a default: the cursor lands there, enter picks it, and the reason is in the footer, in refusal's own words when a check is why the higher-ranked candidate lost.

## The derivation ("Set up a chain for me")

1. **Probe** (read-only): providers with keys, hosts that answer (timeout, one try), plan sign-in, Ollama's pulled models, the reviewer's family, the session's billing and context. Model lists are fetched only for providers with a key already saved, at no token cost.
2. **Pool**: every model seen in a fetched list or Ollama's pulled list. No invented models: the derivation never proposes a name it has not seen from a provider.
3. **Filter**: `failover::refusal` per candidate against a Now shaped like this session, so the model that ran out, the reviewer's family (while review is on), unreadable providers and context-misfits never enter as defaults. Every refusal is remembered.
4. **Order and cut**: the pool ordered by the costs rule, cut to the first 3 that pass. Cloud models fill the chain first; when a local model passes, the last slot is kept for the best one, so the chain ends on the machine's backstop. With fewer cloud models, local ones fill what is left, still last. A chain longer than what one run-out can usefully walk is noise.
5. **Confirm**: the proposal with each entry's reason and each dropped candidate's refusal line (shown, not hidden - the mockup already does this). Consents per entry, defaults No/Drop, nothing written before the confirm.

If the pool is empty or everything is refused, the derivation says exactly what was probed and why nothing was proposed, and points at the specific-model door. It never falls back to guessing names.

The derivation does not replace the checks or the consents; it is a front end on `pick`'s logic run ahead of time. If refusal changes, the proposal changes with it, because it calls the same function.

## Measured usage

- Metric: sessions started in the last 30 days, keyed by each session's first model. Read from each transcript's first line (the `dizzi_session` entry: model and start time) when the wizard opens. Not cached: a transcript last written before the window began cannot have started inside it, so only recent files are read, and the cost is bounded by recent activity rather than the home's history. Read-only, home-local, shown home-local - nothing leaves the machine (D8).
- Cost: one scan per open, on the probe's thread while the door shows. If the sessions directory is unreadable, the fallback in the source section applies and is stated where the list is shown.
- The same scan orders the models column inside a provider (A step 3), not just the ★.

## Decisions (answered 2026-12-14)

1. **One chain per home.** `~/.dizzi/failover.toml` stays one ordered chain; no `for = "model"` field. Each person has their own home, and most people want one chain. In the specific-model wizard, picking the model the chain is for only steers the ★ and the order of the fallback list; it does not scope the entry. The mockups' "(for claude-opus-5-5)" labels are not built. If per-model chains are ever wanted: an optional `for` on an entry, entries without it apply to every model, and a session that failed over keeps following its starting model's entries.
2. **The run-out stop offers the wizard.** When usage runs out and no fallback passes, the stop grows the menu (Set up a chain for me / Set up for a specific model / Not now), only at a terminal and never under `-p`. `/failover setup` opens the same menu.
3. **The usage scan is on.** It reads local transcripts only (no model call, no network, no tokens), so one flag, `DIZZI_FAILOVER_SETUP=off`, turns off the wizard and the scan together.
4. **Source ★:** what ran out, else most started over 30 days, tie to `last.json`, then list order; nothing known marks nothing (built: `failover_setup::recommend_source`).
5. **Follower ★:** price is a tiebreak only (built: `failover_setup::recommend_fallback`).
6. **"Set up a chain for me" proposes at most 3 fallbacks.**
7. **Local models are always the bottom of a chain** (2026-12-15): cloud usage is spent before any model on this machine, and another account comes before the bill that ran out. Replaces the original order (same bill first, free local second). A local model keeps the last slot of a proposal when one passes.

Build order: the specific-model wizard, then "Set up a chain for me", then the edit screen. Each is tried end to end in a real `dizzi run` before the next.

## What stays out

- Nothing turns a built check off. Consent adds what `pick` allows; it never disables (`refusal` has no config, failover.md).
- No price or ranking data from the network beyond the provider's own model list.
- No silent defaults upward: every jump past rank 1 in the costs order is visible on the row, and the money ranks are consented.
- No auto-rebuild of a chain the user wrote by hand: `/failover setup` edits what is there and the confirm says exactly what will be appended.

## As built (2026-12-14)

- Front door: the run-out stop grows the menu at a terminal when the session has failover on and the error is `failover::Exhausted`; `/failover setup` opens it any time. Not under `-p`, not with `DIZZI_FAILOVER_SETUP=off` (today's stop text, and `/failover setup` is refused as an unknown verb).
- Probe: each set-up provider's model list (what `/model` lists), billing and readiness per model as `pick` builds them, the reviewer's family as dizzid resolves it, the chain, the usage scan, `last.json`. A chain that does not read stops the wizard with the read error; nothing is written.
- Models not for chat (embeddings, speech, image, moderation; `failover_setup::for_chat`, by name) are left out of the pool: OpenAI's list holds them, and the name tiebreak would otherwise propose one.
- A: the providers column shows each provider's models with the source ★; Enter takes the ★ where the row holds it, → opens the column (most started first, filter by typing). The follower list is one flat list in the costs order with each row's billing and rank reason, refusals in refusal's words (unpickable), and "Type another". The mockup's provider-first follower picker (step 5) is not built: the flat list filters by typing instead. The window is always asked (no provider says one); empty declares none.
- C: the session's model is the source, so it is in the pool only when it is what ran out (then refused in refusal's words). The reviewer's family is refused like any other check (the decision text), not kept behind a question as mockup C step 3 drew it; A still asks Drop/Keep. Metered entries ask their consent per entry, and No drops the entry.
- Appends are in place (`failover::append`): the file's text is kept, the result must read back as the old chain plus the new entries, and a file that does not read is never touched. `/failover add`, `remove` and `clear` still rewrite the file without comments.
- Not built: the edit screen (mockup B, `/failover edit`).
- Decision 7 (2026-12-15) verified end to end the same way with a second, healthy cloud host: the proposal put `cloud:glm` first and both Ollama models last, and the next prompt failed over to the cloud model, which answered.
- Verified end to end in a real `dizzi run` in a pty against a local host answering 429 `insufficient_quota`, with a running Ollama as the free fallback: the stop offered the menu, "Set up a chain for me" proposed and wrote two Ollama models, and the next prompt failed over to the first; `/failover setup` through the specific-model door wrote one entry with a declared window; with `DIZZI_FAILOVER_SETUP=off` the stop and `/failover` were as before and no file was written.
