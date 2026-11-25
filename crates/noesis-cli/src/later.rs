//! `noesis later` and `noesis eval intentions` (intentions.md): listing
//! intentions and printing the report.

use std::fmt::Write;

use noesis_contracts::{Intention, IntentionArm, IntentionReport, JudgeReport};
use noesis_intentions::{utc_date, Cue};
use noesis_memory::report::{rate_difference, MIN_TURNS_PER_ARM};

use crate::eval_memory::{plural, share, signed};

pub fn render_list(is: &[Intention]) -> String {
    if is.is_empty() {
        return "no intentions\n".to_string();
    }
    let mut o = String::new();
    for i in is {
        let cue = Cue::from_stored(&i.cue_kind, i.cue.as_deref())
            .map(|c| c.describe())
            .unwrap_or_else(|_| i.cue_kind.clone());
        let arm = if i.arm == "withheld" {
            " (withheld)"
        } else {
            ""
        };
        let text: String = i.text.chars().take(80).collect();
        let _ = writeln!(
            o,
            "{}  {:<8} {}  {:<5} fired {}  {cue}{arm}  {text}",
            i.id,
            i.state,
            utc_date(i.created_at),
            i.source,
            i.fires
        );
    }
    o
}

pub fn render_report(r: &IntentionReport, days: u32) -> String {
    let mut o = String::new();
    let created = r.shown.created + r.withheld.created + r.human.created;
    let _ = writeln!(
        o,
        "last {}: {} created; {} in {}",
        plural(u64::from(days), "day"),
        plural(created, "intention"),
        plural(r.firings, "firing"),
        plural(r.sessions_fired, "session")
    );
    let _ = writeln!(o);
    let _ = writeln!(
        o,
        "  {:<30}{:>14}{:>14}{:>14}",
        "", "agent, shown", "agent, held", "human"
    );
    let arms = [&r.shown, &r.withheld, &r.human];
    let row = |o: &mut String, label: &str, f: &dyn Fn(&IntentionArm) -> String| {
        let _ = writeln!(
            o,
            "  {label:<30}{:>14}{:>14}{:>14}",
            f(arms[0]),
            f(arms[1]),
            f(arms[2])
        );
    };
    row(&mut o, "created", &|a| a.created.to_string());
    row(&mut o, "fired", &|a| a.fired.to_string());
    row(&mut o, "done within 7 days of firing", &|a| {
        share(a.done_within_week, a.fired)
    });
    row(&mut o, "done / dropped / expired", &|a| {
        format!("{}/{}/{}", a.done, a.dropped, a.expired)
    });
    row(&mut o, "still open", &|a| a.open.to_string());
    row(&mut o, "matured (fired 8+ days ago)", &|a| {
        a.matured.to_string()
    });
    row(&mut o, "judged done within 8 days", &|a| {
        share(a.judged_done, a.matured)
    });
    row(&mut o, "median days to done", &|a| {
        a.median_days_to_done
            .map_or("-".to_string(), |d| format!("{d:.1}"))
    });
    let _ = writeln!(o);
    let (s, w) = (&r.shown, &r.withheld);
    match rate_difference((s.judged_done, s.matured), (w.judged_done, w.matured)) {
        Some((d, lo, hi)) => {
            let _ = writeln!(
                o,
                "judged done, shown - withheld: {} (95%: {} to {})",
                signed(d),
                signed(lo),
                signed(hi)
            );
        }
        None => {
            let _ = writeln!(
                o,
                "judged done, shown - withheld: too few matured agent intentions ({MIN_TURNS_PER_ARM} per arm needed)"
            );
        }
    }
    let _ = writeln!(
        o,
        "judge: {} in the window, {} with a failure",
        plural(r.judge_runs, "run"),
        r.judge_failures
    );
    let _ = writeln!(o);
    let _ = writeln!(
        o,
        "The comparison uses the judge's verdicts, given alike to both arms; done/dropped also counts the agent's own `done:` lines, which only shown intentions can have."
    );
    o
}

pub fn render_judge(r: &JudgeReport, dry_run: bool) -> String {
    let mut o = format!(
        "{}{} asked in {}; {} judged\n",
        if dry_run { "dry run: " } else { "" },
        plural(r.asked, "intention"),
        plural(r.repos, "repo"),
        r.judged.len()
    );
    for j in &r.judged {
        let _ = writeln!(o, "  {}  {:<9} {}", j.id, j.judgment, j.why);
    }
    for d in &r.dropped {
        let _ = writeln!(o, "  dropped: {d}");
    }
    for e in &r.errors {
        let _ = writeln!(o, "  failed: {e}");
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_shows_cue_state_and_arm() {
        let i = Intention {
            id: "i-0a1b2c".into(),
            repo_id: "r".into(),
            cue_kind: "place".into(),
            cue: Some("path:docs/*.md".into()),
            text: "update the guide".into(),
            source: "agent".into(),
            arm: "withheld".into(),
            state: "open".into(),
            created_session: None,
            created_at: 1_795_382_016,
            closed_at: None,
            reason: None,
            fires: 2,
            judgment: None,
            judged_at: None,
        };
        let out = render_list(&[i]);
        assert_eq!(
            out,
            "i-0a1b2c  open     2026-11-22  agent fired 2  at path:docs/*.md (withheld)  update the guide\n"
        );
        assert_eq!(render_list(&[]), "no intentions\n");
    }

    #[test]
    fn the_report_has_one_column_per_arm() {
        let r = IntentionReport {
            shown: IntentionArm {
                created: 3,
                fired: 2,
                done: 1,
                done_within_week: 1,
                open: 2,
                median_days_to_done: Some(1.5),
                ..IntentionArm::default()
            },
            human: IntentionArm {
                created: 1,
                ..IntentionArm::default()
            },
            firings: 3,
            sessions_fired: 2,
            ..IntentionReport::default()
        };
        let out = render_report(&r, 1);
        assert!(out.contains("too few matured agent intentions"), "{out}");
        assert!(
            out.starts_with("last 1 day: 4 intentions created; 3 firings in 2 sessions"),
            "{out}"
        );
        let line = out
            .lines()
            .find(|l| l.contains("done within 7 days"))
            .unwrap();
        assert!(
            line.contains("1/2 (50%)") && line.trim_end().ends_with('-'),
            "{line}"
        );
        assert!(out.contains("1.5"), "{out}");
    }
}
