//! Failover setup's recommendations (docs/failover-setup.md): the row the
//! setup wizard marks with ★. Pure: the caller brings the candidates, the
//! session, prices and which model recent sessions started on.
//!
//! The order is the costs list in docs/failover.md read left to right: one
//! step down is one more cost accepted. The built checks (`failover::refusal`)
//! still decide what can be taken; this only orders what they allow.

use std::cmp::Ordering;

use crate::failover::{family, refusal, Billing, Candidate, Now};

/// Where a fallback sits in the costs order, best first. Usage runs out
/// per account, so another account comes before the one that ran out, and
/// cloud usage is spent before any model on this machine: local models are
/// always the bottom of a chain (decided 2026-12-15).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rank {
    /// Another vendor, no new kind of bill: the data goes to a new processor.
    CrossVendor,
    /// Same vendor, same bill: likely spent with what ran out, but trying
    /// it costs one refused request and no money.
    SameBill,
    /// Same vendor on a new bill.
    SameVendorNewBill,
    /// Another vendor on a new bill.
    CrossVendorNewBill,
    /// A model on this machine: no bill, the data stays here (D8), and the
    /// last resort.
    Free,
}

/// Moving onto `to` starts paying in a way `from` did not.
fn new_bill(from: Billing, to: Billing) -> bool {
    to != Billing::Free && to != from
}

/// Where `c` sits as a fallback for the session in `now`.
pub fn rank(c: &Candidate, now: &Now) -> Rank {
    if c.billing == Billing::Free {
        return Rank::Free;
    }
    let same = family(&c.settings.provider, &c.settings.model)
        == family(&now.current.provider, &now.current.model);
    match (same, new_bill(now.billing, c.billing)) {
        (true, false) => Rank::SameBill,
        (true, true) => Rank::SameVendorNewBill,
        (false, false) => Rank::CrossVendor,
        (false, true) => Rank::CrossVendorNewBill,
    }
}

/// `candidates` in the costs order, refused ones included: the order the
/// wizard lists followers in. Ties go to a declared context window (it
/// was checked), then the cheaper known output price, then the name, so
/// the order never depends on the order the candidates came in.
pub fn costs_order(
    candidates: &[Candidate],
    now: &Now,
    out_price: impl Fn(&Candidate) -> Option<f64>,
) -> Vec<usize> {
    let key = |c: &Candidate| (rank(c, now), c.entry.context.is_none());
    let price = |a: Option<f64>, b: Option<f64>| match (a, b) {
        (Some(a), Some(b)) => a.total_cmp(&b),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    };
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    order.sort_by(|&i, &j| {
        let (a, b) = (&candidates[i], &candidates[j]);
        key(a)
            .cmp(&key(b))
            .then_with(|| price(out_price(a), out_price(b)))
            .then_with(|| a.entry.model.cmp(&b.entry.model))
    });
    order
}

/// The fallback to mark: the first in the costs order that no built check
/// refuses once the `metered` consent the wizard asks next is given, as
/// `derive` judges it; otherwise a metered cloud model would lose the ★ to
/// a local one. `None` when every candidate is refused: the wizard then
/// marks nothing rather than a refused row.
pub fn recommend_fallback(
    candidates: &[Candidate],
    now: &Now,
    out_price: impl Fn(&Candidate) -> Option<f64>,
) -> Option<usize> {
    costs_order(candidates, now, out_price)
        .into_iter()
        .find(|&i| refusal_with_consent(&candidates[i], now).is_none())
}

/// Taking `c` would move the session onto metered billing: the wizard
/// asks for the `metered` consent, defaulting to No.
pub fn needs_metered(c: &Candidate, now: &Now) -> bool {
    c.billing == Billing::Metered && now.billing != Billing::Metered
}

/// Why `c` cannot be taken even with the `metered` consent the wizard
/// asks for: `refusal`'s own line, so no wording drifts from the runtime.
pub fn refusal_with_consent(c: &Candidate, now: &Now) -> Option<String> {
    let mut consented = c.clone();
    consented.entry.metered = true;
    refusal(&consented, now)
}

/// At most this many fallbacks are proposed: two cloud models and the local
/// backstop cover a real run-out.
pub const MAX_PROPOSED: usize = 3;

/// What "Set up a chain for me" proposes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    /// Indexes into the candidates, in the order to write them.
    pub chain: Vec<usize>,
    /// Candidates a built check refuses, each with `refusal`'s line. Shown,
    /// never hidden.
    pub dropped: Vec<(usize, String)>,
}

/// The derivation (docs/failover-setup.md): every candidate checked by
/// `refusal` (with the `metered` consent assumed, since the confirm asks
/// for it), the rest in the costs order, cut to `MAX_PROPOSED`. Cloud
/// models come first; when a local one passes, the last slot is kept for
/// it, so a chain always ends on the machine's backstop. The pool is only
/// what providers listed: this never invents a model.
pub fn derive(
    candidates: &[Candidate],
    now: &Now,
    out_price: impl Fn(&Candidate) -> Option<f64>,
) -> Proposal {
    let mut p = Proposal {
        chain: Vec::new(),
        dropped: Vec::new(),
    };
    let mut passing = Vec::new();
    for i in costs_order(candidates, now, out_price) {
        match refusal_with_consent(&candidates[i], now) {
            Some(why) => p.dropped.push((i, why)),
            None => passing.push(i),
        }
    }
    let local = |i: &usize| candidates[*i].billing == Billing::Free;
    let backstop = usize::from(passing.iter().any(local));
    p.chain = passing
        .iter()
        .copied()
        .filter(|i| !local(i))
        .take(MAX_PROPOSED - backstop)
        .collect();
    // The costs order puts local models last, so they follow the cloud.
    let room = MAX_PROPOSED - p.chain.len();
    p.chain
        .extend(passing.iter().copied().filter(local).take(room));
    p
}

/// Whether a listed model is one a session can talk to. Providers list
/// everything their key reaches (OpenAI's list holds embeddings, speech
/// and image models); those are left out of the followers by name, so a
/// derivation never proposes one.
pub fn for_chat(model: &str) -> bool {
    const NOT_CHAT: [&str; 13] = [
        "embed",
        "tts",
        "whisper",
        "dall-e",
        "moderation",
        "transcribe",
        "audio",
        "realtime",
        "image",
        "babbage",
        "davinci",
        "sora",
        "rerank",
    ];
    let m = model.to_lowercase();
    !NOT_CHAT.iter().any(|w| m.contains(w))
}

/// Why a fallback sits where it does, as a row says it.
pub fn reason(r: Rank) -> &'static str {
    match r {
        Rank::SameBill => "same bill: may have run out with it",
        Rank::Free => "on this machine: the last resort",
        Rank::SameVendorNewBill => "same vendor, a new bill",
        Rank::CrossVendor => "another account, no new kind of bill",
        Rank::CrossVendorNewBill => "another vendor, a new bill",
    }
}

/// Sessions started this long ago or less count toward the source ★.
pub const START_WINDOW_SECS: i64 = 30 * 24 * 60 * 60;

/// The model a session started on and when, from its transcript's first
/// line (the `dizzi_session` entry), labelled as sessions label models.
/// `None` for a line that is not one.
pub fn session_start(first_line: &str) -> Option<(String, i64)> {
    let v: serde_json::Value = serde_json::from_str(first_line).ok()?;
    if v["subtype"] != "dizzi_session" {
        return None;
    }
    let provider = v["provider"].as_str()?;
    let model = v["model"].as_str()?;
    let at = dizzi_episodes::prompts::parse_rfc3339(v["timestamp"].as_str()?)?;
    let label = crate::api::Settings {
        provider: provider.parse().ok()?,
        model: model.to_string(),
        ..crate::api::Settings::default()
    }
    .model_label();
    Some((label, at))
}

/// The order a models column is shown in: the ★ first, then the most
/// started, then the provider's own order.
pub fn usage_order(models: &[String], starts: &[String], star: Option<usize>) -> Vec<usize> {
    let count = |m: &String| starts.iter().filter(|s| *s == m).count();
    let mut order: Vec<usize> = (0..models.len()).collect();
    order.sort_by_key(|&i| (Some(i) != star, std::cmp::Reverse(count(&models[i])), i));
    order
}

/// The model to mark when asking which model a chain is for. `models` is
/// the picker's list, in the order shown; `starts` holds the first model
/// of each recent session (the caller keeps the window, 30 days). The
/// model that ran out wins, when the wizard opened because it did; then
/// the most started, ties going to `last` (the last model used) and then
/// to the list's order. `None` when nothing is known: no ★ is better
/// than one that claims a reason it does not have.
pub fn recommend_source(
    models: &[String],
    ran_out: Option<&str>,
    starts: &[String],
    last: Option<&str>,
) -> Option<usize> {
    let at = |m: &str| models.iter().position(|x| x == m);
    if let Some(i) = ran_out.and_then(at) {
        return Some(i);
    }
    let count = |m: &String| starts.iter().filter(|s| *s == m).count();
    let most = models.iter().map(count).max().unwrap_or(0);
    if most == 0 {
        return last.and_then(at);
    }
    let tied: Vec<usize> = (0..models.len())
        .filter(|&i| count(&models[i]) == most)
        .collect();
    last.and_then(at)
        .filter(|i| tied.contains(i))
        .or_else(|| tied.first().copied())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{parse_model, Settings};
    use crate::failover::{Entry, Family, Review};

    fn settings(m: &str) -> Settings {
        let (provider, model) = parse_model(m).unwrap();
        Settings {
            provider,
            model,
            ..Settings::default()
        }
    }

    fn candidate(args: &str, billing: Billing) -> Candidate {
        let entry = Entry::parse_args(args).unwrap();
        Candidate {
            settings: settings(args.split_whitespace().next().unwrap()),
            entry,
            billing,
            ready: Ok(()),
        }
    }

    fn now<'a>(current: &'a Settings, billing: Billing, review: &'a Review) -> Now<'a> {
        Now {
            current,
            billing,
            context: 1000,
            tried: &[],
            review,
        }
    }

    #[test]
    fn rank_reads_the_costs_list_left_to_right() {
        let plan = settings("chatgpt:gpt-5.5");
        let off = Review::Off;
        let n = now(&plan, Billing::Plan, &off);
        let r = |m: &str, b| rank(&candidate(m, b), &n);
        assert_eq!(r("chatgpt:gpt-5.5-mini", Billing::Plan), Rank::SameBill);
        assert_eq!(r("ollama:qwen3:8b", Billing::Free), Rank::Free);
        assert_eq!(
            r("openai:gpt-5.5", Billing::Metered),
            Rank::SameVendorNewBill
        );
        assert_eq!(
            r("anthropic:claude-sonnet-5-5", Billing::Metered),
            Rank::CrossVendorNewBill
        );
        // A model on this machine is local whatever its family: always last.
        assert_eq!(r("ollama:gpt-oss:20b", Billing::Free), Rank::Free);
        // From a metered session another metered vendor is no new bill.
        let metered = settings("anthropic:claude-opus-5-5");
        let n = now(&metered, Billing::Metered, &off);
        assert_eq!(
            rank(&candidate("openai:gpt-5.5", Billing::Metered), &n),
            Rank::CrossVendor
        );
        // Another account first, then the account that ran out, then new
        // bills; local models always last (cloud usage is spent first).
        let order = [
            Rank::CrossVendor,
            Rank::SameBill,
            Rank::SameVendorNewBill,
            Rank::CrossVendorNewBill,
            Rank::Free,
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
    }

    #[test]
    fn the_fallback_star_is_the_cheapest_cost_class_no_check_refuses() {
        let current = settings("anthropic:claude-opus-5-5");
        let off = Review::Off;
        let n = now(&current, Billing::Metered, &off);
        let none = |_: &Candidate| None;
        let cands = [
            candidate("openai:gpt-5.5", Billing::Metered),
            candidate("ollama:qwen3:8b", Billing::Free),
            candidate("anthropic:claude-sonnet-5-5", Billing::Metered),
        ];
        // Another account with no new kind of bill comes first.
        assert_eq!(recommend_fallback(&cands, &n, none), Some(0));

        // The reviewer's family is refused, so the next class gets the star:
        // the same bill, still ahead of the local model.
        let review = Review::Family(Family::OpenAI);
        let n = now(&current, Billing::Metered, &review);
        assert_eq!(recommend_fallback(&cands, &n, none), Some(2));

        // The model that ran out is never marked; nothing left marks nothing.
        let n = now(&current, Billing::Metered, &off);
        let only = [candidate("anthropic:claude-opus-5-5", Billing::Metered)];
        assert_eq!(recommend_fallback(&only, &n, none), None);
    }

    #[test]
    fn fallback_ties_go_to_a_declared_window_then_price_then_name() {
        let current = settings("anthropic:claude-opus-5-5");
        let off = Review::Off;
        let n = now(&current, Billing::Metered, &off);
        let window = [
            candidate("anthropic:claude-b", Billing::Metered),
            candidate("anthropic:claude-c context=200000", Billing::Metered),
        ];
        assert_eq!(recommend_fallback(&window, &n, |_| None), Some(1));

        let priced = [
            candidate("anthropic:claude-b", Billing::Metered),
            candidate("anthropic:claude-c", Billing::Metered),
            candidate("anthropic:claude-d", Billing::Metered),
        ];
        let price = |c: &Candidate| match c.entry.model.as_str() {
            "claude-b" => None,
            "claude-c" => Some(10.0),
            _ => Some(4.0),
        };
        // A known price beats an unknown one, and the cheaper wins.
        assert_eq!(recommend_fallback(&priced, &n, price), Some(2));
        // All unknown: the name decides, so the answer does not depend on order.
        let reversed = [
            candidate("anthropic:claude-d", Billing::Metered),
            candidate("anthropic:claude-b", Billing::Metered),
        ];
        assert_eq!(recommend_fallback(&reversed, &n, |_| None), Some(1));
    }

    #[test]
    fn the_source_star_is_what_ran_out_then_what_sessions_start_on() {
        let models: Vec<String> = ["opus", "sonnet", "gpt"].map(String::from).to_vec();
        let starts: Vec<String> = [
            "sonnet",
            "gpt",
            "sonnet",
            "gpt",
            "elsewhere",
            "elsewhere",
            "elsewhere",
        ]
        .map(String::from)
        .to_vec();
        // What ran out wins over any count.
        assert_eq!(
            recommend_source(&models, Some("opus"), &starts, None),
            Some(0)
        );
        // A tie between sonnet and gpt goes to the last model used...
        assert_eq!(
            recommend_source(&models, None, &starts, Some("gpt")),
            Some(2)
        );
        // ...and, when the last model is not tied, to the list's order.
        assert_eq!(
            recommend_source(&models, None, &starts, Some("opus")),
            Some(1)
        );
        // A model not on the list does not win by its count.
        let one = ["gpt".to_string()];
        assert_eq!(
            recommend_source(&models, Some("elsewhere"), &one, None),
            Some(2)
        );
        // No sessions: the last model, or no star at all.
        assert_eq!(
            recommend_source(&models, None, &[], Some("sonnet")),
            Some(1)
        );
        assert_eq!(recommend_source(&models, None, &[], None), None);
    }

    #[test]
    fn the_derivation_checks_orders_and_cuts_to_three_never_hiding_a_refusal() {
        let current = settings("chatgpt:gpt-5.5");
        let review = Review::Family(Family::Anthropic);
        let n = now(&current, Billing::Plan, &review);
        let mut no_key = candidate("openai:gpt-4.1", Billing::Metered);
        no_key.ready = Err("no key".into());
        let cands = [
            candidate("anthropic:claude-sonnet-5-5", Billing::Metered),
            candidate("openai:gpt-5.5", Billing::Metered),
            candidate("ollama:qwen3:8b", Billing::Free),
            candidate("chatgpt:gpt-5.5", Billing::Plan),
            candidate("chatgpt:gpt-5.5-mini", Billing::Plan),
            no_key,
            candidate("groq:kimi-k2", Billing::Metered),
            candidate("ollama:llama3.2:3b", Billing::Free),
        ];
        let p = derive(&cands, &n, |_| None);
        let names: Vec<&str> = p
            .chain
            .iter()
            .map(|&i| cands[i].entry.model.as_str())
            .collect();
        // Cloud first in the costs order; the last slot is kept for the
        // best local model (ties by name), which is always at the bottom.
        assert_eq!(
            names,
            [
                "chatgpt:gpt-5.5-mini",
                "openai:gpt-5.5",
                "ollama:llama3.2:3b"
            ]
        );
        let dropped: Vec<String> = p
            .dropped
            .iter()
            .map(|(i, w)| format!("{} {w}", cands[*i].entry.model))
            .collect();
        let all = dropped.join("\n");
        for part in [
            "chatgpt:gpt-5.5 is the model that ran out",
            "claude-sonnet-5-5 is the reviewer's family (Anthropic)",
            "openai:gpt-4.1 no key",
        ] {
            assert!(all.contains(part), "{part:?} not in\n{all}");
        }
        // The metered consent is the confirm's question, not a refusal.
        assert!(!all.contains("metered billing"), "{all}");
        assert!(needs_metered(&cands[1], &n) && !needs_metered(&cands[2], &n));
        // Nothing passes: an empty chain, every refusal kept.
        let only = [candidate("chatgpt:gpt-5.5", Billing::Plan)];
        let p = derive(&only, &n, |_| None);
        assert!(p.chain.is_empty() && p.dropped.len() == 1);
    }

    #[test]
    fn a_session_start_is_read_from_the_first_line() {
        let line = serde_json::json!({"type": "system", "subtype": "dizzi_session",
            "provider": "openai", "model": "gpt-5.5", "system": "long",
            "timestamp": "2026-12-01T10:00:00.000Z"})
        .to_string();
        let (label, at) = session_start(&line).unwrap();
        assert_eq!(label, "openai:gpt-5.5");
        assert_eq!(
            at,
            dizzi_episodes::prompts::parse_rfc3339("2026-12-01T10:00:00Z").unwrap()
        );
        let anthropic = line.replace("\"openai\"", "\"anthropic\"");
        assert_eq!(session_start(&anthropic).unwrap().0, "gpt-5.5");
        assert_eq!(
            session_start(&line.replace("dizzi_session", "dizzi_settings")),
            None
        );
        assert_eq!(session_start("not json"), None);
    }

    #[test]
    fn a_models_column_puts_the_star_first_then_the_most_started() {
        let models: Vec<String> = ["a", "b", "c", "d"].map(String::from).to_vec();
        let starts: Vec<String> = ["c", "b", "c", "x"].map(String::from).to_vec();
        assert_eq!(usage_order(&models, &starts, Some(3)), [3, 2, 1, 0]);
        assert_eq!(usage_order(&models, &[], None), [0, 1, 2, 3]);
    }

    #[test]
    fn models_not_for_chat_are_told_by_name() {
        for m in [
            "text-embedding-3-small",
            "tts-1",
            "whisper-1",
            "dall-e-3",
            "gpt-image-1",
            "omni-moderation-latest",
            "gpt-4o-mini-transcribe",
            "gpt-4o-realtime-preview",
            "gpt-audio",
            "babbage-002",
            "nomic-embed-text:latest",
        ] {
            assert!(!for_chat(m), "{m}");
        }
        for m in [
            "gpt-5.5",
            "claude-sonnet-5-5",
            "qwen3:8b",
            "o4-mini",
            "codex-mini",
        ] {
            assert!(for_chat(m), "{m}");
        }
    }

    #[test]
    fn local_models_are_the_backstop_never_ahead_of_cloud() {
        let current = settings("chatgpt:gpt-5.5");
        let off = Review::Off;
        let n = now(&current, Billing::Plan, &off);
        let names = |cands: &[Candidate]| -> Vec<String> {
            derive(cands, &n, |_| None)
                .chain
                .iter()
                .map(|&i| cands[i].entry.model.clone())
                .collect()
        };
        let cloud = [
            candidate("openai:gpt-5.5", Billing::Metered),
            candidate("anthropic:claude-sonnet-5-5", Billing::Metered),
            candidate("groq:kimi-k2", Billing::Metered),
            candidate("chatgpt:gpt-5.5-mini", Billing::Plan),
        ];
        // No local model: three cloud entries.
        assert_eq!(names(&cloud).len(), 3);
        // A local one takes the last slot, under the cloud.
        let mut with_local = cloud.to_vec();
        with_local.insert(0, candidate("ollama:qwen3:8b", Billing::Free));
        let got = names(&with_local);
        assert_eq!(got.len(), 3);
        assert_eq!(got[2], "ollama:qwen3:8b", "{got:?}");
        // Few cloud entries: the locals fill what is left, still last.
        let few = [
            candidate("ollama:qwen3:8b", Billing::Free),
            candidate("ollama:llama3.2:3b", Billing::Free),
            candidate("groq:kimi-k2", Billing::Metered),
        ];
        assert_eq!(
            names(&few),
            ["groq:kimi-k2", "ollama:llama3.2:3b", "ollama:qwen3:8b"]
        );
        // The ★ never lands on a local model while a cloud one passes.
        assert_eq!(recommend_fallback(&few, &n, |_| None), Some(2));
    }
}
