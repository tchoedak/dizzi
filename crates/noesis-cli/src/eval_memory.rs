//! `noesis eval memory`: prints noesisd's memory report (memory.md section
//! 6). The withheld comparison decides whether item 2 stays; the rest
//! supports it.

use std::fmt::Write;

use noesis_contracts::{ArmOutcomes, MemoryReport};
use noesis_memory::report::{rate_difference, MIN_TURNS_PER_ARM};

/// A row's count and denominator on one arm.
type Rate = fn(&ArmOutcomes) -> (u64, u64);

pub fn render(r: &MemoryReport, days: u32) -> String {
    let mut o = String::new();
    let _ = writeln!(
        o,
        "last {}: {} ({} shown, {} withheld) in {} and {}",
        plural(u64::from(days), "day"),
        plural(r.surfacings_shown + r.surfacings_withheld, "surfacing"),
        r.surfacings_shown,
        r.surfacings_withheld,
        plural(r.shown.turns + r.withheld.turns + r.unmatched_turns, "turn"),
        plural(r.sessions, "session"),
    );
    let _ = writeln!(o);
    let _ = writeln!(
        o,
        "withheld comparison (a turn takes the arm of its first surfacing; outcomes count from it):"
    );
    let _ = writeln!(
        o,
        "  {:<24}{:>12}{:>12}   shown - withheld (95%)",
        "", "shown", "withheld"
    );
    let (s, w) = (&r.shown, &r.withheld);
    let _ = writeln!(o, "  {:<24}{:>12}{:>12}", "turns", s.turns, w.turns);
    let rows: [(&str, Rate); 4] = [
        ("gate blocked", |a| (a.blocked, a.turns)),
        ("a check failed", |a| (a.failed_check, a.turns)),
        ("re-edited a file", |a| (a.re_edited, a.turns)),
        ("next prompt corrected", |a| (a.corrected, a.next_prompt)),
    ];
    for (label, f) in rows {
        let (a, b) = (f(s), f(w));
        let diff = match rate_difference(a, b) {
            Some((d, lo, hi)) => format!("{} ({} to {})", signed(d), signed(lo), signed(hi)),
            None => "-".to_string(),
        };
        let _ = writeln!(
            o,
            "  {label:<24}{:>12}{:>12}   {diff}",
            share(a.0, a.1),
            share(b.0, b.1)
        );
    }
    let median = |a: &ArmOutcomes| {
        a.median_loop_length
            .map_or("-".to_string(), |m| format!("{m:.1}"))
    };
    let _ = writeln!(
        o,
        "  {:<24}{:>12}{:>12}",
        "median loop length",
        median(s),
        median(w)
    );
    if s.turns < MIN_TURNS_PER_ARM || w.turns < MIN_TURNS_PER_ARM {
        let _ = writeln!(
            o,
            "  too few turns for a difference: {MIN_TURNS_PER_ARM} per arm needed"
        );
    }
    if r.mixed_turns > 0 || r.unmatched_turns > 0 {
        let _ = writeln!(
            o,
            "  {} turns also had a surfacing on the other arm; {} left out (no episode for the surfacing's call)",
            r.mixed_turns, r.unmatched_turns
        );
    }
    let _ = writeln!(o);

    let judged = r.judged_used + r.judged_ignored + r.judged_wrong;
    let _ = writeln!(
        o,
        "precision: {} of {judged} judged shown surfacings used ({}), {} ignored, {} wrong; {} not judged yet",
        r.judged_used,
        pct(r.judged_used, judged),
        r.judged_ignored,
        r.judged_wrong,
        r.unjudged
    );
    let _ = writeln!(
        o,
        "recall checks: {} run, {} failed ({})",
        r.recall_checks,
        r.recall_failed,
        pct(r.recall_failed, r.recall_checks)
    );
    let store: Vec<String> = r
        .memories
        .iter()
        .map(|c| format!("{} {} {}", c.count, c.state, c.source))
        .collect();
    let total: u64 = r.memories.iter().map(|c| c.count).sum();
    let _ = writeln!(
        o,
        "store: {}{}{}",
        plural(total, "memory"),
        if store.is_empty() { "" } else { ": " },
        store.join(", ")
    );
    let _ = writeln!(
        o,
        "sleep: {} written in the window, {} since rejected by the human",
        plural(r.sleep_created, "memory"),
        r.sleep_rejected
    );
    let _ = writeln!(
        o,
        "surfaced text: {} chars shown and {} withheld; at most {} shown in one session",
        r.chars_shown, r.chars_withheld, r.max_chars_shown
    );
    let seeded = &r.seeded;
    match &seeded.error {
        Some(e) => {
            let _ = writeln!(o, "seeded recall: could not run: {e}");
        }
        None => {
            let _ = writeln!(
                o,
                "seeded recall: {} of {} ({}), {} unexpected",
                seeded.surfaced,
                seeded.expected,
                pct(seeded.surfaced, seeded.expected),
                seeded.unexpected
            );
            for m in &seeded.misses {
                let _ = writeln!(o, "  {m}");
            }
        }
    }
    let _ = writeln!(o);
    let _ = writeln!(
        o,
        "Corrections are a wording heuristic, applied alike to both arms. Precision is model-judged: it informs weights, the comparison decides."
    );
    o
}

pub(crate) fn share(n: u64, of: u64) -> String {
    if of == 0 {
        "-".to_string()
    } else {
        format!("{n}/{of} ({})", pct(n, of))
    }
}

pub(crate) fn plural(n: u64, word: &str) -> String {
    match (n, word) {
        (1, _) => format!("1 {word}"),
        (_, "memory") => format!("{n} memories"),
        _ => format!("{n} {word}s"),
    }
}

pub(crate) fn pct(n: u64, of: u64) -> String {
    if of == 0 {
        "-".to_string()
    } else {
        format!("{:.0}%", n as f64 * 100.0 / of as f64)
    }
}

pub(crate) fn signed(x: f64) -> String {
    format!("{:+.0}%", x * 100.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use noesis_contracts::{SeededRecall, StateCount};

    #[test]
    fn small_samples_show_rates_but_no_difference() {
        let r = MemoryReport {
            shown: ArmOutcomes {
                turns: 2,
                blocked: 1,
                next_prompt: 1,
                corrected: 1,
                median_loop_length: Some(2.0),
                ..ArmOutcomes::default()
            },
            withheld: ArmOutcomes {
                turns: 1,
                ..ArmOutcomes::default()
            },
            unjudged: 2,
            sessions: 2,
            memories: vec![StateCount {
                state: "active".into(),
                source: "human".into(),
                count: 1,
            }],
            seeded: SeededRecall {
                expected: 5,
                surfaced: 4,
                misses: vec!["read a file: expected [\"db\"], got []".into()],
                ..SeededRecall::default()
            },
            ..MemoryReport::default()
        };
        let out = render(&r, 7);
        let line = out.lines().find(|l| l.contains("gate blocked")).unwrap();
        assert!(
            line.contains("1/2 (50%)") && line.contains("0/1 (0%)") && line.ends_with(" -"),
            "{line}"
        );
        assert!(out.contains("too few turns for a difference"), "{out}");
        assert!(out.contains("store: 1 memory: 1 active human"), "{out}");
        assert!(out.contains("sleep: 0 memories written"), "{out}");
        assert!(out.contains("seeded recall: 4 of 5 (80%), 0 unexpected\n  read a file"));
    }

    #[test]
    fn enough_turns_print_the_difference() {
        let arm = |turns, blocked| ArmOutcomes {
            turns,
            blocked,
            ..ArmOutcomes::default()
        };
        let r = MemoryReport {
            shown: arm(40, 10),
            withheld: arm(40, 20),
            ..MemoryReport::default()
        };
        let out = render(&r, 14);
        let line = out.lines().find(|l| l.contains("gate blocked")).unwrap();
        assert!(line.ends_with("-25% (-44% to -4%)"), "{line}");
        assert!(!out.contains("too few turns"), "{out}");
    }
}
