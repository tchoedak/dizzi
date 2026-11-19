//! The live gate report: how the evidence gate behaved on real turns, and
//! the item 1 secondary metrics (prediction accuracy, loop length before
//! success). Built from recorded episodes and stop decisions; no IO.

use std::collections::BTreeMap;

use noesis_contracts::{Episode, GateReport, StopRecord};

/// One turn: its episodes and its stop decisions, each oldest first.
pub struct TurnLog<'a> {
    pub episodes: &'a [Episode],
    pub stops: &'a [StopRecord],
}

pub fn gate_report(turns: &[TurnLog]) -> GateReport {
    let mut r = GateReport::default();
    let mut loops: Vec<u64> = Vec::new();
    for t in turns {
        add_predictions(&mut r, t.episodes);
        add_loop(&mut r, &mut loops, t.episodes);
        let Some(last) = t.stops.last() else {
            continue;
        };
        r.turns += 1;
        if t.stops.iter().any(|s| s.decision == "shadow-block") {
            r.shadow_blocked += 1;
        }
        let Some(block) = t.stops.iter().find(|s| s.decision == "block") else {
            match last.reason.as_str() {
                "no-edits" => r.allowed_no_edits += 1,
                "verified" => r.allowed_verified += 1,
                _ => r.allowed_other += 1,
            }
            continue;
        };
        r.blocked += 1;
        if block.declared == Some(true) {
            r.blocked_while_declared += 1;
        }
        let checked_after = t
            .episodes
            .iter()
            .any(|e| e.seq > block.after_seq && e.kind == "verify");
        if !last.unverified {
            r.after_block_verified += 1;
        } else if checked_after {
            r.after_block_checks_failed += 1;
        } else if last.declared == Some(true) {
            r.after_block_declared += 1;
        } else {
            r.after_block_nothing += 1;
        }
    }
    r.median_loop_length = median(&mut loops);
    r
}

fn add_predictions(r: &mut GateReport, episodes: &[Episode]) {
    for e in episodes.iter().filter(|e| e.kind == "verify") {
        r.verifications += 1;
        if e.prediction.is_some() {
            r.predicted += 1;
        }
        match e.verdict.as_deref() {
            Some("match") => r.predictions_matched += 1,
            Some("mismatch") => r.predictions_mismatched += 1,
            _ => {}
        }
    }
}

/// Loop length: checks run from a turn's first failed check to the first
/// passing one after it, both counted.
fn add_loop(r: &mut GateReport, loops: &mut Vec<u64>, episodes: &[Episode]) {
    let checks: Vec<&Episode> = episodes.iter().filter(|e| e.kind == "verify").collect();
    let Some(first_fail) = checks.iter().position(|e| e.outcome == "fail") else {
        return;
    };
    r.turns_with_failure += 1;
    if let Some(pass) = checks[first_fail..].iter().position(|e| e.outcome == "ok") {
        r.recovered += 1;
        loops.push(pass as u64 + 1);
    }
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

/// Groups stop records by turn, keeping their order.
pub fn stops_by_turn(
    stops: Vec<StopRecord>,
) -> BTreeMap<(String, Option<String>), Vec<StopRecord>> {
    let mut out: BTreeMap<_, Vec<StopRecord>> = BTreeMap::new();
    for s in stops {
        out.entry((s.session_id.clone(), s.prompt_id.clone()))
            .or_default()
            .push(s);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(seq: i64, kind: &str, outcome: &str) -> Episode {
        Episode {
            id: format!("e{seq}"),
            seq,
            session_id: "s".into(),
            prompt_id: Some("p".into()),
            tool: "Bash".into(),
            summary: String::new(),
            kind: kind.into(),
            verify_class: None,
            outcome: outcome.into(),
            exit_code: None,
            duration_ms: None,
            prediction: None,
            verdict: None,
            verdict_detail: None,
            ended_at: 0,
            tree_fp: None,
            tree_root: None,
            tree_base: None,
        }
    }

    fn stop(
        after: i64,
        decision: &str,
        reason: &str,
        unverified: bool,
        declared: Option<bool>,
    ) -> StopRecord {
        StopRecord {
            session_id: "s".into(),
            prompt_id: Some("p".into()),
            after_seq: after,
            decision: decision.into(),
            reason: reason.into(),
            unverified,
            declared,
            at: 0,
        }
    }

    fn report(turns: &[(Vec<Episode>, Vec<StopRecord>)]) -> GateReport {
        let logs: Vec<TurnLog> = turns
            .iter()
            .map(|(e, s)| TurnLog {
                episodes: e,
                stops: s,
            })
            .collect();
        gate_report(&logs)
    }

    #[test]
    fn blocked_turns_are_followed_to_how_they_ended() {
        let block = |declared| stop(1, "block", "unverified-edits", true, declared);
        let r = report(&[
            // Blocked, then ran the tests and passed.
            (
                vec![ep(1, "edit", "ok"), ep(2, "verify", "ok")],
                vec![block(None), stop(2, "allow", "loop-guard", false, None)],
            ),
            // Blocked, ran the tests, they failed, the loop guard let it go.
            (
                vec![ep(1, "edit", "ok"), ep(2, "verify", "fail")],
                vec![block(None), stop(2, "allow", "loop-guard", true, None)],
            ),
            // Blocked, then said it was unverified; it had already said so.
            (
                vec![ep(1, "edit", "ok")],
                vec![
                    block(Some(true)),
                    stop(1, "allow", "loop-guard", true, Some(true)),
                ],
            ),
            // Blocked, then ended with nothing.
            (
                vec![ep(1, "edit", "ok")],
                vec![
                    block(Some(false)),
                    stop(1, "allow", "loop-guard", true, Some(false)),
                ],
            ),
            // Never blocked.
            (
                vec![ep(1, "other", "ok")],
                vec![stop(1, "allow", "no-edits", false, None)],
            ),
            (
                vec![ep(1, "edit", "ok"), ep(2, "verify", "ok")],
                vec![stop(2, "allow", "verified", false, None)],
            ),
            // Another Stop hook blocked first; noesis only saw the guard.
            (vec![], vec![stop(0, "allow", "loop-guard", false, None)]),
            // Gate off: would have blocked.
            (
                vec![ep(1, "edit", "ok")],
                vec![stop(1, "shadow-block", "unverified-edits", true, None)],
            ),
            // No stop recorded (the session ended mid-turn): not a turn here.
            (vec![ep(1, "edit", "ok")], vec![]),
        ]);
        assert_eq!(r.turns, 8);
        assert_eq!(r.blocked, 4);
        assert_eq!(
            (
                r.after_block_verified,
                r.after_block_checks_failed,
                r.after_block_declared,
                r.after_block_nothing
            ),
            (1, 1, 1, 1)
        );
        assert_eq!(r.blocked_while_declared, 1);
        assert_eq!(
            (r.allowed_no_edits, r.allowed_verified, r.allowed_other),
            (1, 1, 2),
            "the shadow block and the foreign guard are allowed-other"
        );
        assert_eq!(r.shadow_blocked, 1);
    }

    #[test]
    fn predictions_and_loop_length_are_measured_over_checks() {
        let mut fail = ep(1, "verify", "fail");
        fail.prediction = Some("passes".into());
        fail.verdict = Some("mismatch".into());
        let mut pass = ep(3, "verify", "ok");
        pass.prediction = Some("passes".into());
        pass.verdict = Some("match".into());
        let r = report(&[
            // fail, edit, pass: 2 checks to green.
            (vec![fail, ep(2, "edit", "ok"), pass], vec![]),
            // fail, fail, fail, pass: 4.
            (
                vec![
                    ep(1, "verify", "fail"),
                    ep(2, "verify", "fail"),
                    ep(3, "verify", "fail"),
                    ep(4, "verify", "ok"),
                ],
                vec![],
            ),
            // Never recovered.
            (vec![ep(1, "verify", "fail")], vec![]),
            // Passed first time: not a loop.
            (vec![ep(1, "verify", "ok")], vec![]),
        ]);
        assert_eq!((r.verifications, r.predicted), (8, 2));
        assert_eq!((r.predictions_matched, r.predictions_mismatched), (1, 1));
        assert_eq!((r.turns_with_failure, r.recovered), (3, 2));
        assert_eq!(r.median_loop_length, Some(3.0));
        assert_eq!(r.turns, 0, "turns count only those that reached Stop");
    }

    #[test]
    fn stops_group_by_turn_in_order() {
        let mut a = stop(1, "block", "unverified-edits", true, None);
        let b = stop(2, "allow", "loop-guard", false, None);
        let mut c = stop(0, "allow", "no-edits", false, None);
        c.prompt_id = Some("q".into());
        a.at = 1;
        let g = stops_by_turn(vec![a.clone(), c.clone(), b.clone()]);
        assert_eq!(g[&("s".into(), Some("p".into()))], vec![a, b]);
        assert_eq!(g[&("s".into(), Some("q".into()))], vec![c]);
    }
}
