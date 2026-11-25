//! The intention report (intentions.md section 6). Pure: the daemon gathers
//! intentions and their first firings.

use std::collections::HashSet;

use noesis_contracts::{Intention, IntentionArm, IntentionReport};

use crate::judge::JUDGE_WINDOW_SECS;

const WEEK: i64 = 7 * 86_400;

/// An intention with its first firing, if it fired.
#[derive(Debug, Clone)]
pub struct Row {
    pub intention: Intention,
    pub first_fired_at: Option<i64>,
}

/// `firings` and `sessions` are counted by the store over the same window.
/// An intention has matured once its judge window has passed since it
/// first fired; the judge only judges within it, so a `done` judgment of a
/// matured intention is one inside the window.
pub fn report(rows: &[Row], firings: u64, sessions: &HashSet<String>, now: i64) -> IntentionReport {
    let mut r = IntentionReport {
        firings,
        sessions_fired: sessions.len() as u64,
        ..IntentionReport::default()
    };
    let mut days: [Vec<f64>; 3] = Default::default();
    for row in rows {
        let i = &row.intention;
        let k = if i.source == "human" {
            2
        } else if i.arm == "withheld" {
            1
        } else {
            0
        };
        let arm: &mut IntentionArm = match k {
            0 => &mut r.shown,
            1 => &mut r.withheld,
            _ => &mut r.human,
        };
        arm.created += 1;
        match i.state.as_str() {
            "done" => arm.done += 1,
            "dropped" => arm.dropped += 1,
            "expired" => arm.expired += 1,
            _ => arm.open += 1,
        }
        if let Some(first) = row.first_fired_at {
            arm.fired += 1;
            if i.state == "done" && i.closed_at.is_some_and(|c| c - first <= WEEK) {
                arm.done_within_week += 1;
            }
            if now - first >= JUDGE_WINDOW_SECS {
                arm.matured += 1;
                arm.judged_done += u64::from(i.judgment.as_deref() == Some("done"));
            }
        }
        if let (Some(c), "done") = (i.closed_at, i.state.as_str()) {
            days[k].push((c - i.created_at) as f64 / 86_400.0);
        }
    }
    for (k, arm) in [&mut r.shown, &mut r.withheld, &mut r.human]
        .into_iter()
        .enumerate()
    {
        arm.median_days_to_done = median(&mut days[k]);
    }
    r
}

fn median(v: &mut [f64]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let n = v.len();
    Some(if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(source: &str, arm: &str, state: &str, closed: Option<i64>, fired: Option<i64>) -> Row {
        Row {
            intention: Intention {
                id: "i".into(),
                repo_id: "r".into(),
                cue_kind: "next-session".into(),
                cue: None,
                text: "t".into(),
                source: source.into(),
                arm: arm.into(),
                state: state.into(),
                created_session: None,
                created_at: 0,
                closed_at: closed,
                reason: None,
                fires: u32::from(fired.is_some()),
                judgment: None,
                judged_at: None,
            },
            first_fired_at: fired,
        }
    }

    #[test]
    fn arms_split_by_source_and_draw() {
        let day = 86_400;
        let rows = vec![
            row("agent", "shown", "done", Some(2 * day), Some(day)),
            row("agent", "shown", "done", Some(20 * day), Some(day)),
            row("agent", "shown", "expired", None, Some(day)),
            row("agent", "shown", "open", None, None),
            row("agent", "withheld", "open", None, Some(day)),
            row("human", "shown", "dropped", Some(day), Some(day)),
        ];
        let sessions: HashSet<String> = ["s1".to_string(), "s2".to_string()].into();
        let mut rows = rows;
        rows[0].intention.judgment = Some("done".into());
        rows[4].intention.judgment = Some("not-done".into());
        let r = report(&rows, 5, &sessions, 20 * day);
        assert_eq!((r.shown.matured, r.shown.judged_done), (3, 1));
        assert_eq!((r.withheld.matured, r.withheld.judged_done), (1, 0));
        assert_eq!(report(&rows, 5, &sessions, 2 * day).shown.matured, 0);
        assert_eq!((r.shown.created, r.shown.fired, r.shown.done), (4, 3, 2));
        assert_eq!(
            (r.shown.done_within_week, r.shown.expired, r.shown.open),
            (1, 1, 1)
        );
        assert_eq!(r.shown.median_days_to_done, Some(11.0));
        assert_eq!(
            (r.withheld.created, r.withheld.fired, r.withheld.open),
            (1, 1, 1)
        );
        assert_eq!((r.human.created, r.human.dropped), (1, 1));
        assert_eq!((r.firings, r.sessions_fired), (5, 2));
    }
}
