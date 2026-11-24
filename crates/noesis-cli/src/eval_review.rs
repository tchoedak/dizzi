//! `noesis eval review`: prints noesisd's review report (review.md section
//! 4). The comparison decides whether item 5 stays; the rest supports it.

use std::fmt::Write;

use noesis_contracts::{NamedCount, ReviewArm, ReviewReport};
use noesis_memory::report::{rate_difference, MIN_TURNS_PER_ARM};

use crate::eval_memory::{plural, share, signed};

/// A row's count and denominator on one arm.
type Rate = fn(&ReviewArm) -> (u64, u64);

pub fn render(r: &ReviewReport, days: u32) -> String {
    let mut o = String::new();
    let (a, w) = (&r.reviewed, &r.withheld);
    let _ = writeln!(
        o,
        "last {}: {} ({} reviewed, {} withheld) in {}; wakes at {} and above",
        plural(u64::from(days), "day"),
        plural(a.turns + w.turns, "turn"),
        a.turns,
        w.turns,
        plural(r.sessions, "session"),
        r.wake_at
    );
    let _ = writeln!(o);
    let _ = writeln!(
        o,
        "review comparison (each turn with edits is reviewed or withheld at random):"
    );
    let _ = writeln!(
        o,
        "  {:<26}{:>12}{:>12}   reviewed - withheld (95%)",
        "", "reviewed", "withheld"
    );
    let _ = writeln!(o, "  {:<26}{:>12}{:>12}", "turns", a.turns, w.turns);
    let rows: [(String, Rate); 3] = [
        ("next prompt corrected".into(), |x| {
            (x.corrected, x.next_prompt)
        }),
        ("next turn re-edited".into(), |x| (x.re_edited, x.next_turn)),
        (format!("a finding at {}+", r.wake_at), |x| {
            (x.wake_worthy, x.turns)
        }),
    ];
    for (label, f) in rows {
        let (x, y) = (f(a), f(w));
        let diff = match rate_difference(x, y) {
            Some((d, lo, hi)) => format!("{} ({} to {})", signed(d), signed(lo), signed(hi)),
            None => "-".to_string(),
        };
        let _ = writeln!(
            o,
            "  {label:<26}{:>12}{:>12}   {diff}",
            share(x.0, x.1),
            share(y.0, y.1)
        );
    }
    if a.turns < MIN_TURNS_PER_ARM || w.turns < MIN_TURNS_PER_ARM {
        let _ = writeln!(
            o,
            "  too few turns for a difference: {MIN_TURNS_PER_ARM} per arm needed"
        );
    }
    let _ = writeln!(
        o,
        "  findings on withheld turns come from shadow reviews: what review would have said"
    );
    let _ = writeln!(o);
    let _ = writeln!(
        o,
        "reviews: reviewed arm {}; withheld arm {}",
        counts(&a.statuses),
        counts(&w.statuses)
    );
    let _ = writeln!(
        o,
        "findings: reviewed arm {}; withheld arm {}; {} invalid dropped",
        counts(&a.findings),
        counts(&w.findings),
        r.invalid_findings
    );
    let _ = writeln!(
        o,
        "woke: {}, {} with a linked fix turn, {} of which changed code",
        plural(r.woke, "session"),
        r.fix_linked,
        r.fix_changed_code
    );
    let time = match (r.median_secs, r.max_secs) {
        (Some(m), Some(x)) => format!("median {m:.0}s, longest {x}s"),
        _ => "-".to_string(),
    };
    let _ = writeln!(
        o,
        "review time: {time}; {} skipped by the daily limit",
        r.skipped_limit
    );
    let _ = writeln!(o);
    let _ = writeln!(
        o,
        "Corrections are a wording heuristic, applied alike to both arms. Every claimed turn counts in its arm, so failed reviews count against review."
    );
    o
}

fn counts(c: &[NamedCount]) -> String {
    if c.is_empty() {
        return "none".to_string();
    }
    c.iter()
        .map(|n| format!("{} {}", n.count, n.name))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arm(turns: u64, corrected: u64) -> ReviewArm {
        ReviewArm {
            turns,
            next_prompt: turns,
            corrected,
            ..ReviewArm::default()
        }
    }

    #[test]
    fn small_samples_show_rates_and_counts() {
        let r = ReviewReport {
            reviewed: ReviewArm {
                statuses: vec![
                    NamedCount {
                        name: "done".into(),
                        count: 2,
                    },
                    NamedCount {
                        name: "failed".into(),
                        count: 1,
                    },
                ],
                findings: vec![NamedCount {
                    name: "P1".into(),
                    count: 2,
                }],
                wake_worthy: 1,
                ..arm(3, 1)
            },
            withheld: arm(2, 1),
            sessions: 2,
            woke: 1,
            fix_linked: 1,
            fix_changed_code: 1,
            median_secs: Some(71.0),
            max_secs: Some(130),
            wake_at: "P1".into(),
            ..ReviewReport::default()
        };
        let out = render(&r, 7);
        assert!(
            out.starts_with(
                "last 7 days: 5 turns (3 reviewed, 2 withheld) in 2 sessions; wakes at P1"
            ),
            "{out}"
        );
        let line = out
            .lines()
            .find(|l| l.contains("next prompt corrected"))
            .unwrap();
        assert!(
            line.contains("1/3 (33%)") && line.contains("1/2 (50%)") && line.ends_with(" -"),
            "{line}"
        );
        assert!(out.contains("a finding at P1+"), "{out}");
        assert!(out.contains("too few turns"), "{out}");
        assert!(
            out.contains("reviews: reviewed arm 2 done, 1 failed; withheld arm none"),
            "{out}"
        );
        assert!(
            out.contains("woke: 1 session, 1 with a linked fix turn, 1 of which changed code"),
            "{out}"
        );
        assert!(out.contains("median 71s, longest 130s"), "{out}");
    }

    #[test]
    fn enough_turns_print_the_difference() {
        let r = ReviewReport {
            reviewed: arm(40, 10),
            withheld: arm(40, 20),
            wake_at: "P1".into(),
            ..ReviewReport::default()
        };
        let out = render(&r, 14);
        let line = out
            .lines()
            .find(|l| l.contains("next prompt corrected"))
            .unwrap();
        assert!(line.ends_with("-25% (-44% to -4%)"), "{line}");
        assert!(!out.contains("too few turns"), "{out}");
    }
}
