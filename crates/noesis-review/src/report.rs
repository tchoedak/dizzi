//! The review report (review.md section 4). Pure: the daemon gathers each
//! review and what followed it, this turns them into numbers.

use std::collections::{BTreeMap, HashSet};

use noesis_contracts::{Finding, NamedCount, ReviewReport};
use noesis_memory::report::is_correction;

use crate::Severity;

pub const ARM_REVIEWED: &str = "reviewed";
pub const ARM_WITHHELD: &str = "withheld";
pub const STATUS_SKIPPED_LIMIT: &str = "skipped-limit";

/// One review as the store recorded it.
#[derive(Debug, Clone, Default)]
pub struct ReviewRow {
    pub session_id: String,
    pub arm: String,
    pub status: String,
    /// Paths the turn edited, as episodes record them.
    pub files: Vec<String>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub findings: Vec<Finding>,
    pub invalid: u64,
    pub woke: bool,
    pub fix_prompt_id: Option<String>,
}

/// What came after a reviewed turn.
#[derive(Debug, Clone, Default)]
pub struct Followup {
    /// The first human prompt at or after the review started.
    pub next_prompt: Option<String>,
    /// Paths the next human turn edited; `None` without a next turn.
    pub next_turn_edits: Option<Vec<String>>,
    /// Whether the fix turn edited anything; `None` without a linked one.
    pub fix_edited: Option<bool>,
}

pub fn report(rows: &[(ReviewRow, Followup)], wake_at: Severity) -> ReviewReport {
    let mut r = ReviewReport {
        wake_at: wake_at.name().to_string(),
        ..ReviewReport::default()
    };
    let mut statuses: [BTreeMap<String, u64>; 2] = Default::default();
    let mut severities: [BTreeMap<String, u64>; 2] = Default::default();
    let mut sessions = HashSet::new();
    let mut secs = Vec::new();
    for (row, after) in rows {
        sessions.insert(row.session_id.as_str());
        if row.status == STATUS_SKIPPED_LIMIT {
            r.skipped_limit += 1;
            continue;
        }
        let i = usize::from(row.arm != ARM_REVIEWED);
        let arm = if i == 0 {
            &mut r.reviewed
        } else {
            &mut r.withheld
        };
        arm.turns += 1;
        *statuses[i].entry(row.status.clone()).or_default() += 1;
        if let Some(p) = &after.next_prompt {
            arm.next_prompt += 1;
            arm.corrected += u64::from(is_correction(p));
        }
        if let Some(edits) = &after.next_turn_edits {
            arm.next_turn += 1;
            arm.re_edited += u64::from(edits.iter().any(|e| row.files.contains(e)));
        }
        for f in &row.findings {
            *severities[i].entry(f.severity.clone()).or_default() += 1;
        }
        if row
            .findings
            .iter()
            .filter_map(|f| Severity::parse(&f.severity))
            .any(|s| s.reaches(wake_at))
        {
            arm.wake_worthy += 1;
        }
        r.invalid_findings += row.invalid;
        if row.woke {
            r.woke += 1;
            if row.fix_prompt_id.is_some() {
                r.fix_linked += 1;
            }
            r.fix_changed_code += u64::from(after.fix_edited == Some(true));
        }
        if let Some(end) = row.ended_at {
            secs.push(end - row.started_at);
        }
    }
    for (i, arm) in [&mut r.reviewed, &mut r.withheld].into_iter().enumerate() {
        arm.statuses = named(&statuses[i]);
        arm.findings = named(&severities[i]);
    }
    r.sessions = sessions.len() as u64;
    secs.sort_unstable();
    r.max_secs = secs.last().copied();
    r.median_secs = match secs.len() {
        0 => None,
        n if n % 2 == 1 => Some(secs[n / 2] as f64),
        n => Some((secs[n / 2 - 1] + secs[n / 2]) as f64 / 2.0),
    };
    r
}

fn named(m: &BTreeMap<String, u64>) -> Vec<NamedCount> {
    m.iter()
        .map(|(name, count)| NamedCount {
            name: name.clone(),
            count: *count,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(sev: &str) -> Finding {
        Finding {
            severity: sev.into(),
            file: "a".into(),
            line: None,
            summary: "s".into(),
            failure_scenario: "f".into(),
        }
    }

    fn row(arm: &str, status: &str, session: &str) -> ReviewRow {
        ReviewRow {
            session_id: session.into(),
            arm: arm.into(),
            status: status.into(),
            files: vec!["/r/src/a.rs".into()],
            started_at: 100,
            ended_at: Some(160),
            ..ReviewRow::default()
        }
    }

    #[test]
    fn arms_count_every_claimed_turn_and_their_followups() {
        let mut woke = row(ARM_REVIEWED, "done", "s1");
        woke.findings = vec![finding("P1"), finding("P3")];
        woke.woke = true;
        woke.fix_prompt_id = Some("f".into());
        let mut failed = row(ARM_REVIEWED, "failed", "s2");
        failed.ended_at = Some(400);
        let mut shadow = row(ARM_WITHHELD, "done", "s3");
        shadow.findings = vec![finding("P0")];
        shadow.invalid = 1;
        let rows = vec![
            (
                woke,
                Followup {
                    next_prompt: Some("thanks, now the docs".into()),
                    next_turn_edits: Some(vec!["/r/docs/x.md".into()]),
                    fix_edited: Some(true),
                },
            ),
            (failed, Followup::default()),
            (
                shadow,
                Followup {
                    next_prompt: Some("no, that still fails".into()),
                    next_turn_edits: Some(vec!["/r/src/a.rs".into()]),
                    fix_edited: None,
                },
            ),
            (
                row(ARM_WITHHELD, STATUS_SKIPPED_LIMIT, "s3"),
                Followup::default(),
            ),
        ];
        let r = report(&rows, Severity::P1);
        assert_eq!(r.reviewed.turns, 2);
        assert_eq!((r.reviewed.corrected, r.reviewed.next_prompt), (0, 1));
        assert_eq!((r.reviewed.re_edited, r.reviewed.next_turn), (0, 1));
        assert_eq!(r.reviewed.wake_worthy, 1);
        assert_eq!(
            r.reviewed.statuses,
            vec![
                NamedCount {
                    name: "done".into(),
                    count: 1
                },
                NamedCount {
                    name: "failed".into(),
                    count: 1
                }
            ]
        );
        assert_eq!(r.withheld.turns, 1);
        assert_eq!((r.withheld.corrected, r.withheld.re_edited), (1, 1));
        assert_eq!(r.withheld.wake_worthy, 1);
        assert_eq!(r.withheld.findings[0].name, "P0");
        assert_eq!((r.woke, r.fix_linked, r.fix_changed_code), (1, 1, 1));
        assert_eq!((r.skipped_limit, r.invalid_findings, r.sessions), (1, 1, 3));
        assert_eq!((r.median_secs, r.max_secs), (Some(60.0), Some(300)));
    }
}
