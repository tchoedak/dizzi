# Failover setup: the recommendation and the derivation

Status: **proposed 2026-12-14**. Nothing here is built. This holds the two algorithms the setup-wizard mockups (docs/mockups/failover/) deliberately left open: the ★ on a picker row, and "Set up a chain for me". Build order is mockup order: the specific-model wizard (A) first, the derivation (C) second; both behind the ablation flag the mockups state.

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

docs/failover.md lists the costs of switching: money, data, review decorrelation (11.1), calibration (2.7, 11.2), quality, context and cache, effort and tools. The ordering of every candidate list is that list read left to right. One rank down is one more accepted cost:

1. Same vendor, same bill, smaller or cheaper (plan to the plan's smaller model; a cheap model on the same key). Nothing new is accepted.
2. Free local (no new bill, data stays on the machine, D8). Family is usually not the reviewer's, so 11.1 holds.
3. Same vendor, different bill (needs the `metered` consent: a new bill, but same processor and family).
4. Cross-vendor, free or already-billed (new processor; the `metered` consent is not billed, but data leaves).
5. Cross-vendor, metered (both a new bill and a new processor; always consented).

That order matches what other harnesses do (failover.md's survey): downgrade inside one vendor and one bill freely; never move vendor or onto metered billing without the user saying so. It is a preference order, not a policy: the built checks (`failover::refusal`) still refuse what they refuse, and consent is asked per entry by the wizard whatever the rank.

## ★ for the source (which model is the chain for)

The row dizzi marks, in order:

1. The model that ran out, when the wizard opened from the run-out stop: that is the source the chain is for.
2. Otherwise the home's most-started model: the first model of each session, counted over sessions started in the last 30 days. "Starts a session" is the right quantity because the source question is which model you run, and a resume keeps the model it failed over to - the first model is the one the session chose.
3. A tie is broken by `last.json` (the last model used), then by the provider's own order.

If transcripts cannot be read quickly (they are scanned lazily and cached; see below), the list falls back to the provider's own order and the footer says so - the mockup already promises this.

## ★ for the follower (what follows it)

The first candidate that passes every built check (`failover::refusal` against a session shaped like this one) in the costs order above. Ties are broken by declared context fit (known windows that fit the session's context win), then by out-price (cheaper wins, where the price is known), then by name. The ★ is only a default: the cursor lands there, enter picks it, and the reason is in the footer, in refusal's own words when a check is why the higher-ranked candidate lost.

## The derivation ("Set up a chain for me")

1. **Probe** (read-only): providers with keys, hosts that answer (timeout, one try), plan sign-in, Ollama's pulled models, the reviewer's family, the session's billing and context. Model lists are fetched only for providers with a key already saved, at no token cost.
2. **Pool**: every model seen in a fetched list or Ollama's pulled list. No invented models: the derivation never proposes a name it has not seen from a provider.
3. **Filter**: `failover::refusal` per candidate against a Now shaped like this session, so the model that ran out, the reviewer's family (while review is on), unreadable providers and context-misfits never enter as defaults. Every refusal is remembered.
4. **Order and cut**: the pool ordered by the costs rule, cut to the first 3 that pass. Three cover the real failure chain: the cheap same-bill model, the free local backstop, and one cross-vendor if configured. A chain longer than what one run-out can usefully walk is noise.
5. **Confirm**: the proposal with each entry's reason and each dropped candidate's refusal line (shown, not hidden - the mockup already does this). Consents per entry, defaults No/Drop, nothing written before the confirm.

If the pool is empty or everything is refused, the derivation says exactly what was probed and why nothing was proposed, and points at the specific-model door. It never falls back to guessing names.

The derivation does not replace the checks or the consents; it is a front end on `pick`'s logic run ahead of time. If refusal changes, the proposal changes with it, because it calls the same function.

## Measured usage

- Metric: sessions started in the last 30 days, keyed by each session's first model. Read from transcripts once, cached in a small file with its timestamp, rescanned when older than a day or when a session is added. Read-only, home-local, shown home-local - nothing leaves the machine (D8).
- Cost: one lazy scan on first open of the wizard. If the scan is slow or the sessions directory unreadable, the fallback in the source section applies and is stated where the list is shown.
- The same scan orders the models column inside a provider (A step 3), not just the ★.

## Open decisions

Numbered so they can be answered by number.

1. **Cold-start source ★.** I propose most-started-over-30-days (above), with `last.json` as tiebreak, because it reflects what this home actually runs rather than the last thing that happened. Alternative: `last.json` alone, simpler, wrong after one deliberate `/model` switch.
2. **Price in the follower ★.** I propose as a tiebreak only, never a reason to rank a costlier class lower - the costs list already handles the big money decisions. Alternative: ignore price entirely; the footer would then sometimes point at the expensive same-class option.
3. **Chain length.** I propose 3. Alternative: as many as pass, which trades a quiet confirm screen for entries the reader will never weigh.
4. **Ablation flags.** The wizard has `DIZZI_FAILOVER_SETUP=off` (mockups, inspiration 15). The usage scan could take its own `DIZZI_FAILOVER_USAGE=off` (scan off, provider order, footer says so). I lean one flag only: the scan is read-only with a stated fallback, and a second flag is a knob nobody turns. Tenzin's call - it is a privacy-adjacent read of all transcripts in the home.
5. **Per-source chains.** One ordered chain per home is what `~/.dizzi/failover.toml` is (failover.md as built). A chain per source model is a file-format change and a routing change; I propose not now, and the wizard's wording ("one pass adds one fallback") already does not promise per-source behavior.

## What stays out

- Nothing turns a built check off. Consent adds what `pick` allows; it never disables (`refusal` has no config, failover.md).
- No price or ranking data from the network beyond the provider's own model list.
- No silent defaults upward: every jump past rank 1 in the costs order is visible on the row, and the money ranks are consented.
- No auto-rebuild of a chain the user wrote by hand: `/failover setup` edits what is there and the confirm says exactly what will be appended.
