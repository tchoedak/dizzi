//! The memory report (memory.md section 6): the withheld comparison over
//! turns, and the supporting metrics. Pure: the daemon gathers the
//! records, this turns them into numbers.
//!
//! A turn belongs to the arm of its first surfacing. Taking any shown
//! surfacing instead would bias the comparison: a turn with more memories
//! is more likely to have one shown, and such turns may be harder.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;

use noesis_contracts::{Episode, Memory, MemoryReport, StateCount, StopRecord};
use regex::Regex;

/// Below this many turns in either arm a difference is not reported.
pub const MIN_TURNS_PER_ARM: u64 = 20;

/// One surfacing as the store recorded it.
#[derive(Debug, Clone)]
pub struct Surfaced {
    pub seq: i64,
    pub memory_id: String,
    pub session_id: String,
    pub prompt_id: Option<String>,
    pub tool_use_id: String,
    pub withheld: bool,
    pub chars: u64,
    pub judgment: Option<String>,
}

/// A turn: session and prompt.
pub type TurnKey = (String, Option<String>);

/// What the daemon recorded for one turn, and the prompt that came after.
#[derive(Debug, Clone, Default)]
pub struct TurnRecord {
    pub episodes: Vec<Episode>,
    pub stops: Vec<StopRecord>,
    pub next_prompt: Option<String>,
}

pub struct ReportInput<'a> {
    pub surfacings: &'a [Surfaced],
    pub turns: &'a HashMap<TurnKey, TurnRecord>,
    /// Every memory in the store.
    pub memories: &'a [Memory],
    /// Recall checks run in the window, and how many failed.
    pub recall_checks: u64,
    pub recall_failed: u64,
    pub since: i64,
}

/// The turns the surfacings fall in, each once, in surfacing order.
pub fn turn_keys(surfacings: &[Surfaced]) -> Vec<TurnKey> {
    let mut seen = HashSet::new();
    surfacings
        .iter()
        .map(|s| (s.session_id.clone(), s.prompt_id.clone()))
        .filter(|k| seen.insert(k.clone()))
        .collect()
}

/// Everything but the seeded recall, which the daemon runs itself.
pub fn report(i: &ReportInput) -> MemoryReport {
    let mut r = MemoryReport::default();
    add_arms(&mut r, i);
    add_surfacing_stats(&mut r, i.surfacings);
    add_store_stats(&mut r, i.memories, i.since);
    r.recall_checks = i.recall_checks;
    r.recall_failed = i.recall_failed;
    r
}

fn add_arms(r: &mut MemoryReport, i: &ReportInput) {
    let mut by_turn: BTreeMap<TurnKey, Vec<&Surfaced>> = BTreeMap::new();
    for s in i.surfacings {
        by_turn
            .entry((s.session_id.clone(), s.prompt_id.clone()))
            .or_default()
            .push(s);
    }
    let mut loops: [Vec<u64>; 2] = [Vec::new(), Vec::new()];
    for (key, mut ss) in by_turn {
        ss.sort_by_key(|s| s.seq);
        let first = ss[0];
        if ss.iter().any(|s| s.withheld != first.withheld) {
            r.mixed_turns += 1;
        }
        let Some(o) = i
            .turns
            .get(&key)
            .and_then(|t| turn_outcome(&first.tool_use_id, t))
        else {
            r.unmatched_turns += 1;
            continue;
        };
        let (arm, loops) = if first.withheld {
            (&mut r.withheld, &mut loops[1])
        } else {
            (&mut r.shown, &mut loops[0])
        };
        arm.turns += 1;
        arm.blocked += u64::from(o.blocked);
        arm.failed_check += u64::from(o.failed_check);
        arm.re_edited += u64::from(o.re_edited);
        if let Some(c) = o.corrected {
            arm.next_prompt += 1;
            arm.corrected += u64::from(c);
        }
        if o.failed_check {
            arm.turns_with_failure += 1;
        }
        if let Some(n) = o.loop_length {
            arm.recovered += 1;
            loops.push(n);
        }
    }
    r.shown.median_loop_length = median(&mut loops[0]);
    r.withheld.median_loop_length = median(&mut loops[1]);
}

/// One turn's outcomes from the surfacing's tool call on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnOutcome {
    pub blocked: bool,
    pub failed_check: bool,
    pub re_edited: bool,
    /// `None` when no prompt followed the turn.
    pub corrected: Option<bool>,
    /// Checks from the first failure to the first pass after it, both
    /// counted; `None` without a failure or a recovery.
    pub loop_length: Option<u64>,
}

/// `None` when the surfacing's tool call has no episode in the turn.
pub fn turn_outcome(tool_use_id: &str, t: &TurnRecord) -> Option<TurnOutcome> {
    let at = t.episodes.iter().find(|e| e.id == tool_use_id)?.seq;
    let blocked = t
        .stops
        .iter()
        .any(|s| s.after_seq >= at && matches!(s.decision.as_str(), "block" | "shadow-block"));
    let checks: Vec<&Episode> = t
        .episodes
        .iter()
        .filter(|e| e.seq > at && e.kind == "verify")
        .collect();
    let first_fail = checks.iter().position(|e| e.outcome == "fail");
    let loop_length = first_fail.and_then(|f| {
        checks[f..]
            .iter()
            .position(|e| e.outcome == "ok")
            .map(|p| p as u64 + 1)
    });
    let mut edited: HashSet<&str> = HashSet::new();
    let mut re_edited = false;
    for e in t.episodes.iter().filter(|e| e.kind == "edit") {
        let paths = edit_paths(&e.summary);
        if e.seq > at && paths.iter().any(|p| edited.contains(p)) {
            re_edited = true;
        }
        edited.extend(paths);
    }
    Some(TurnOutcome {
        blocked,
        failed_check: first_fail.is_some(),
        re_edited,
        corrected: t.next_prompt.as_deref().map(is_correction),
        loop_length,
    })
}

/// An edit's summary is its path; a Codex patch lists its paths
/// space-separated.
pub fn edit_paths(summary: &str) -> Vec<&str> {
    if summary.starts_with('/') {
        vec![summary]
    } else {
        summary.split_whitespace().collect()
    }
}

/// Whether a prompt reads as correcting the turn before it. A wording
/// heuristic: it misses polite corrections and catches some instructions,
/// but it errs alike in both arms, so the difference between them still
/// means something. Sleep leaves real recognition to the model.
pub fn is_correction(prompt: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        let a = "['\u{2019}]?";
        Regex::new(&format!(
            r"(?i)^\W*(no|nope|wrong|stop|wait|undo|revert)\b|^\W*(that{a}s|this is|it{a}s) (not|wrong|incorrect|still|broken)\b|\b(you (didn{a}t|did not|forgot|broke|missed|ignored)|still (fails?|failing|broken|wrong|not)|(doesn{a}t|does not|didn{a}t|did not) work|not what i|why did you|i (said|told you|asked for)|that broke)\b"
        ))
        .expect("correction regex")
    });
    let head: String = prompt.chars().take(300).collect();
    re.is_match(&head)
}

fn add_surfacing_stats(r: &mut MemoryReport, surfacings: &[Surfaced]) {
    let mut per_session: HashMap<&str, u64> = HashMap::new();
    for s in surfacings {
        let shown = per_session.entry(&s.session_id).or_default();
        if s.withheld {
            r.surfacings_withheld += 1;
            r.chars_withheld += s.chars;
            continue;
        }
        r.surfacings_shown += 1;
        r.chars_shown += s.chars;
        *shown += s.chars;
        match s.judgment.as_deref() {
            Some("used") => r.judged_used += 1,
            Some("ignored") => r.judged_ignored += 1,
            Some("wrong") => r.judged_wrong += 1,
            _ => r.unjudged += 1,
        }
    }
    r.sessions = per_session.len() as u64;
    r.max_chars_shown = per_session.values().copied().max().unwrap_or(0);
}

fn add_store_stats(r: &mut MemoryReport, memories: &[Memory], since: i64) {
    let mut counts: BTreeMap<(&str, &str), u64> = BTreeMap::new();
    for m in memories {
        *counts.entry((&m.state, &m.source)).or_default() += 1;
        if m.source == "sleep" && m.created_at >= since {
            r.sleep_created += 1;
            r.sleep_rejected += u64::from(m.state == "rejected");
        }
    }
    r.memories = counts
        .into_iter()
        .map(|((state, source), count)| StateCount {
            state: state.into(),
            source: source.into(),
            count,
        })
        .collect();
}

/// Difference of two rates (`a - b`) with a 95% interval (Agresti-Caffo:
/// one success and one failure added to each arm, so a rate of 0 or 1 in
/// a small arm still gets a width). `None` below [`MIN_TURNS_PER_ARM`].
pub fn rate_difference(a: (u64, u64), b: (u64, u64)) -> Option<(f64, f64, f64)> {
    let ((ka, na), (kb, nb)) = (a, b);
    if na < MIN_TURNS_PER_ARM || nb < MIN_TURNS_PER_ARM {
        return None;
    }
    let diff = ka as f64 / na as f64 - kb as f64 / nb as f64;
    let (pa, pb) = (
        (ka as f64 + 1.0) / (na as f64 + 2.0),
        (kb as f64 + 1.0) / (nb as f64 + 2.0),
    );
    let se = (pa * (1.0 - pa) / (na as f64 + 2.0) + pb * (1.0 - pb) / (nb as f64 + 2.0)).sqrt();
    let mid = pa - pb;
    Some((diff, mid - 1.96 * se, mid + 1.96 * se))
}

fn median(v: &mut [u64]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    let mid = v.len() / 2;
    Some(if v.len() % 2 == 1 {
        v[mid] as f64
    } else {
        (v[mid - 1] + v[mid]) as f64 / 2.0
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(id: &str, seq: i64, kind: &str, outcome: &str, summary: &str) -> Episode {
        Episode {
            id: id.into(),
            seq,
            session_id: "s".into(),
            prompt_id: Some("p".into()),
            tool: "Bash".into(),
            summary: summary.into(),
            kind: kind.into(),
            verify_class: None,
            outcome: outcome.into(),
            exit_code: None,
            duration_ms: None,
            prediction: None,
            verdict: None,
            verdict_detail: None,
            ended_at: seq,
            tree_fp: None,
            tree_root: None,
            tree_base: None,
        }
    }

    fn stop(after_seq: i64, decision: &str) -> StopRecord {
        StopRecord {
            session_id: "s".into(),
            prompt_id: Some("p".into()),
            after_seq,
            decision: decision.into(),
            reason: "unverified-edits".into(),
            unverified: true,
            declared: None,
            at: 0,
        }
    }

    fn surfaced(seq: i64, session: &str, tool_use_id: &str, withheld: bool) -> Surfaced {
        Surfaced {
            seq,
            memory_id: format!("m-{seq}"),
            session_id: session.into(),
            prompt_id: Some("p".into()),
            tool_use_id: tool_use_id.into(),
            withheld,
            chars: 10,
            judgment: None,
        }
    }

    #[test]
    fn outcomes_count_from_the_surfacing_on() {
        let t = TurnRecord {
            episodes: vec![
                ep("e1", 1, "verify", "fail", "cargo test"),
                ep("e2", 2, "edit", "ok", "/r/a.rs"),
                ep("t", 3, "other", "ok", "cat b.rs"),
                ep("e4", 4, "verify", "fail", "cargo test"),
                ep("e5", 5, "edit", "ok", "/r/a.rs"),
                ep("e6", 6, "verify", "unknown", "cargo test | tail"),
                ep("e7", 7, "verify", "ok", "cargo test"),
            ],
            stops: vec![stop(2, "block"), stop(7, "allow")],
            next_prompt: Some("No, that is the wrong file".into()),
        };
        let o = turn_outcome("t", &t).unwrap();
        assert_eq!(
            o,
            TurnOutcome {
                blocked: false,
                failed_check: true,
                re_edited: true,
                corrected: Some(true),
                loop_length: Some(3),
            },
            "the block and the first failure came before the surfacing"
        );
        assert_eq!(turn_outcome("missing", &t), None);

        let t = TurnRecord {
            episodes: vec![
                ep("t", 1, "other", "ok", "cat b.rs"),
                ep("e2", 2, "edit", "ok", "src/a.rs src/b.rs"),
                ep("e3", 3, "edit", "ok", "src/c.rs"),
            ],
            stops: vec![stop(3, "shadow-block")],
            next_prompt: None,
        };
        let o = turn_outcome("t", &t).unwrap();
        assert!(o.blocked, "a shadow block counts: the gate was off");
        assert!(!o.re_edited && !o.failed_check);
        assert_eq!((o.corrected, o.loop_length), (None, None));
    }

    #[test]
    fn a_turn_takes_the_arm_of_its_first_surfacing() {
        let turn = |withheld_first: bool| TurnRecord {
            episodes: vec![
                ep("a", 1, "other", "ok", "cat x"),
                ep("b", 2, "other", "ok", "cat y"),
                ep("c", 3, "verify", "fail", "pytest"),
            ],
            stops: vec![stop(3, if withheld_first { "block" } else { "allow" })],
            next_prompt: Some("thanks, now the docs".into()),
        };
        let mut turns = HashMap::new();
        turns.insert(("s1".to_string(), Some("p".to_string())), turn(false));
        turns.insert(("s2".to_string(), Some("p".to_string())), turn(true));
        let surfacings = vec![
            surfaced(2, "s1", "b", true),
            surfaced(1, "s1", "a", false),
            surfaced(3, "s2", "a", true),
            surfaced(4, "s3", "a", false),
        ];
        let r = report(&ReportInput {
            surfacings: &surfacings,
            turns: &turns,
            memories: &[],
            recall_checks: 3,
            recall_failed: 1,
            since: 0,
        });
        assert_eq!((r.shown.turns, r.withheld.turns), (1, 1));
        assert_eq!((r.shown.blocked, r.withheld.blocked), (0, 1));
        assert_eq!((r.shown.failed_check, r.shown.turns_with_failure), (1, 1));
        assert_eq!((r.shown.next_prompt, r.shown.corrected), (1, 0));
        assert_eq!(r.mixed_turns, 1);
        assert_eq!(r.unmatched_turns, 1, "s3 has no episodes");
        assert_eq!((r.recall_checks, r.recall_failed), (3, 1));
        assert_eq!(
            turn_keys(&surfacings),
            vec![
                ("s1".to_string(), Some("p".to_string())),
                ("s2".to_string(), Some("p".to_string())),
                ("s3".to_string(), Some("p".to_string())),
            ]
        );
    }

    #[test]
    fn surfacings_and_the_store_are_counted() {
        let mut s = vec![
            surfaced(1, "s1", "a", false),
            surfaced(2, "s1", "b", false),
            surfaced(3, "s2", "a", true),
            surfaced(4, "s2", "b", false),
        ];
        s[0].judgment = Some("used".into());
        s[1].judgment = Some("wrong".into());
        let mem = |state: &str, source: &str, created_at: i64| Memory {
            state: state.into(),
            source: source.into(),
            created_at,
            ..Memory::default()
        };
        let memories = vec![
            mem("active", "human", 0),
            mem("probation", "sleep", 100),
            mem("rejected", "sleep", 100),
            mem("rejected", "sleep", 5),
        ];
        let r = report(&ReportInput {
            surfacings: &s,
            turns: &HashMap::new(),
            memories: &memories,
            recall_checks: 0,
            recall_failed: 0,
            since: 50,
        });
        assert_eq!(
            (r.judged_used, r.judged_ignored, r.judged_wrong, r.unjudged),
            (1, 0, 1, 1)
        );
        assert_eq!((r.chars_shown, r.chars_withheld), (30, 10));
        assert_eq!((r.surfacings_shown, r.surfacings_withheld), (3, 1));
        assert_eq!((r.sessions, r.max_chars_shown), (2, 20));
        assert_eq!((r.sleep_created, r.sleep_rejected), (2, 1));
        let count = |state: &str, source: &str| {
            r.memories
                .iter()
                .find(|c| c.state == state && c.source == source)
                .map(|c| c.count)
        };
        assert_eq!(count("rejected", "sleep"), Some(2));
        assert_eq!(count("active", "human"), Some(1));
        assert_eq!(count("stale", "human"), None);
    }

    #[test]
    fn corrections_are_recognized_by_wording() {
        for yes in [
            "No, use the other table",
            "nope",
            "Wait - why did it change the schema?",
            "that's not what I meant",
            "That\u{2019}s wrong",
            "it's still failing",
            "the test still fails on CI",
            "You didn't run the migration",
            "this doesn't work",
            "stop",
            "Revert that",
        ] {
            assert!(is_correction(yes), "{yes}");
        }
        for no in [
            "Now add tests",
            "Nothing else, ship it",
            "notice the cache layer first",
            "thanks, looks good",
            "Implement the retry",
            "Wire it into stopwatch.rs",
        ] {
            assert!(!is_correction(no), "{no}");
        }
    }

    #[test]
    fn differences_need_enough_turns_and_carry_an_interval() {
        assert_eq!(rate_difference((1, 19), (0, 40)), None);
        let (d, lo, hi) = rate_difference((10, 40), (20, 40)).unwrap();
        assert!((d + 0.25).abs() < 1e-9);
        assert!(lo < d && d < hi && hi < 0.0, "{lo} {hi}");
        let (d, lo, hi) = rate_difference((0, 20), (0, 20)).unwrap();
        assert_eq!(d, 0.0);
        assert!(lo < 0.0 && hi > 0.0, "zero rates still get a width");
    }
}
