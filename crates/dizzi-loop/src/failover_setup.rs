//! Failover setup's recommendations (docs/failover-setup.md): the row the
//! setup wizard marks with ★. Pure: the caller brings the candidates, the
//! session, prices and which model recent sessions started on.
//!
//! The order is the costs list in docs/failover.md read left to right: one
//! step down is one more cost accepted. The built checks (`failover::refusal`)
//! still decide what can be taken; this only orders what they allow.

use std::cmp::Ordering;

use crate::failover::{family, refusal, Billing, Candidate, Now};

/// Where a fallback sits in the costs order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rank {
    /// Same vendor, no new bill: nothing new accepted.
    SameBill,
    /// A model on this machine: no bill, and the data stays here (D8).
    Free,
    /// Same vendor on a new bill.
    SameVendorNewBill,
    /// Another vendor, no new bill: the data goes to a new processor.
    CrossVendor,
    /// Another vendor on a new bill.
    CrossVendorNewBill,
}

/// Moving onto `to` starts paying in a way `from` did not.
fn new_bill(from: Billing, to: Billing) -> bool {
    to != Billing::Free && to != from
}

/// Where `c` sits as a fallback for the session in `now`.
pub fn rank(c: &Candidate, now: &Now) -> Rank {
    let same = family(&c.settings.provider, &c.settings.model)
        == family(&now.current.provider, &now.current.model);
    match (same, new_bill(now.billing, c.billing)) {
        (true, false) => Rank::SameBill,
        _ if c.billing == Billing::Free => Rank::Free,
        (true, true) => Rank::SameVendorNewBill,
        (false, false) => Rank::CrossVendor,
        (false, true) => Rank::CrossVendorNewBill,
    }
}

/// The fallback to mark: the first in the costs order that no built check
/// refuses. Ties go to a declared context window (it was checked), then the
/// cheaper known output price, then the name. `None` when every candidate
/// is refused: the wizard then marks nothing rather than a refused row.
pub fn recommend_fallback(
    candidates: &[Candidate],
    now: &Now,
    out_price: impl Fn(&Candidate) -> Option<f64>,
) -> Option<usize> {
    let key = |c: &Candidate| (rank(c, now), c.entry.context.is_none());
    let price = |a: Option<f64>, b: Option<f64>| match (a, b) {
        (Some(a), Some(b)) => a.total_cmp(&b),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    };
    candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| refusal(c, now).is_none())
        .min_by(|(_, a), (_, b)| {
            key(a)
                .cmp(&key(b))
                .then_with(|| price(out_price(a), out_price(b)))
                .then_with(|| a.entry.model.cmp(&b.entry.model))
        })
        .map(|(i, _)| i)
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
        // A free model of the same family is no new bill either.
        assert_eq!(r("ollama:gpt-oss:20b", Billing::Free), Rank::SameBill);
        // From a metered session another metered vendor is no new bill.
        let metered = settings("anthropic:claude-opus-5-5");
        let n = now(&metered, Billing::Metered, &off);
        assert_eq!(
            rank(&candidate("openai:gpt-5.5", Billing::Metered), &n),
            Rank::CrossVendor
        );
        assert!(Rank::SameBill < Rank::Free && Rank::CrossVendor < Rank::CrossVendorNewBill);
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
        // Listed last, but the same vendor and bill come first.
        assert_eq!(recommend_fallback(&cands, &n, none), Some(2));

        // The reviewer's family is refused, so the next class gets the star.
        let review = Review::Family(Family::Anthropic);
        let n = now(&current, Billing::Metered, &review);
        assert_eq!(recommend_fallback(&cands, &n, none), Some(1));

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
}
