//! The comparison: per arm, how often the task was solved and what it cost;
//! then each mechanism arm paired against `full` on the same tasks, which is
//! where small differences show (docs/bench.md, "How to read it").

use std::collections::{BTreeMap, BTreeSet};

use crate::record::{Arm, Outcome, RunRecord};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ArmSummary {
    pub runs: u32,
    pub solved: u32,
    pub failed: u32,
    pub tampered: u32,
    pub timeouts: u32,
    pub errors: u32,
    /// Means over runs that did not error.
    pub cost_usd: Option<f64>,
    pub requests: f64,
    pub tool_admitted: Option<f64>,
    pub wall_secs: f64,
}

fn mean(xs: &[f64]) -> Option<f64> {
    (!xs.is_empty()).then(|| xs.iter().sum::<f64>() / xs.len() as f64)
}

pub fn summarize(records: &[RunRecord]) -> BTreeMap<Arm, ArmSummary> {
    let mut by: BTreeMap<Arm, Vec<&RunRecord>> = BTreeMap::new();
    for r in records {
        by.entry(r.arm).or_default().push(r);
    }
    by.into_iter()
        .map(|(arm, rs)| {
            let mut s = ArmSummary {
                runs: rs.len() as u32,
                ..ArmSummary::default()
            };
            for r in &rs {
                match r.outcome {
                    Outcome::Solved => s.solved += 1,
                    Outcome::Failed => s.failed += 1,
                    Outcome::Tampered => s.tampered += 1,
                    Outcome::Timeout => s.timeouts += 1,
                    Outcome::Error => s.errors += 1,
                }
            }
            let ran: Vec<&&RunRecord> = rs.iter().filter(|r| r.outcome != Outcome::Error).collect();
            let costs: Vec<f64> = ran.iter().filter_map(|r| r.cost_usd).collect();
            s.cost_usd = (costs.len() == ran.len()).then(|| mean(&costs)).flatten();
            s.requests = mean(
                &ran.iter()
                    .map(|r| f64::from(r.requests))
                    .collect::<Vec<_>>(),
            )
            .unwrap_or(0.0);
            let tools: Vec<f64> = ran
                .iter()
                .filter_map(|r| r.tool_admitted.map(|t| t as f64))
                .collect();
            s.tool_admitted = (!tools.is_empty() && tools.len() == ran.len())
                .then(|| mean(&tools))
                .flatten();
            s.wall_secs = mean(&ran.iter().map(|r| r.wall_secs).collect::<Vec<_>>()).unwrap_or(0.0);
            (arm, s)
        })
        .collect()
}

/// One arm against `full` on the tasks both ran (errors left out), each
/// task averaged over its repeats first.
#[derive(Debug, Clone, PartialEq)]
pub struct Paired {
    pub arm: Arm,
    pub tasks: u32,
    /// Mean per-task difference, arm minus full.
    pub solve_rate: f64,
    pub cost_usd: Option<f64>,
    pub tool_admitted: Option<f64>,
    /// Tasks where the arm cost less than full, and more.
    pub cheaper: u32,
    pub dearer: u32,
}

fn per_task(records: &[RunRecord], arm: Arm) -> BTreeMap<String, (f64, Option<f64>, Option<f64>)> {
    let mut by: BTreeMap<String, Vec<&RunRecord>> = BTreeMap::new();
    for r in records
        .iter()
        .filter(|r| r.arm == arm && r.outcome != Outcome::Error)
    {
        by.entry(r.task.clone()).or_default().push(r);
    }
    by.into_iter()
        .map(|(t, rs)| {
            let solved =
                rs.iter().filter(|r| r.outcome == Outcome::Solved).count() as f64 / rs.len() as f64;
            let costs: Vec<f64> = rs.iter().filter_map(|r| r.cost_usd).collect();
            let tools: Vec<f64> = rs
                .iter()
                .filter_map(|r| r.tool_admitted.map(|x| x as f64))
                .collect();
            let cost = (costs.len() == rs.len()).then(|| mean(&costs)).flatten();
            let tool = (tools.len() == rs.len()).then(|| mean(&tools)).flatten();
            (t, (solved, cost, tool))
        })
        .collect()
}

pub fn paired(records: &[RunRecord], arm: Arm) -> Option<Paired> {
    let full = per_task(records, Arm::Full);
    let other = per_task(records, arm);
    let common: BTreeSet<&String> = full.keys().filter(|t| other.contains_key(*t)).collect();
    if common.is_empty() || arm == Arm::Full {
        return None;
    }
    let (mut ds, mut dc, mut dt) = (Vec::new(), Vec::new(), Vec::new());
    let (mut cheaper, mut dearer) = (0, 0);
    let mut costs_complete = true;
    for t in &common {
        let (fs, fc, ft) = full[*t];
        let (os, oc, ot) = other[*t];
        ds.push(os - fs);
        match (oc, fc) {
            (Some(o), Some(f)) => {
                dc.push(o - f);
                if o < f {
                    cheaper += 1;
                } else if o > f {
                    dearer += 1;
                }
            }
            _ => costs_complete = false,
        }
        if let (Some(o), Some(f)) = (ot, ft) {
            dt.push(o - f);
        }
    }
    Some(Paired {
        arm,
        tasks: common.len() as u32,
        solve_rate: mean(&ds).unwrap_or(0.0),
        cost_usd: costs_complete.then(|| mean(&dc)).flatten(),
        tool_admitted: (dt.len() == common.len()).then(|| mean(&dt)).flatten(),
        cheaper,
        dearer,
    })
}

fn opt(v: Option<f64>, f: impl Fn(f64) -> String) -> String {
    v.map_or("-".into(), f)
}

/// The tables for one model's records, without a title. Pairing compares
/// arms of the same model only.
fn render_into(out: &mut String, records: &[RunRecord], pairs_heading: &str) {
    out.push_str("| Arm | Runs | Solved | Failed | Tampered | Timeout | Error | Cost per run | Requests | Tool output admitted | Wall |\n|---|---|---|---|---|---|---|---|---|---|---|\n");
    for (arm, s) in summarize(records) {
        let rate = if s.runs > s.errors {
            format!(
                "{} ({:.0}%)",
                s.solved,
                100.0 * f64::from(s.solved) / f64::from(s.runs - s.errors)
            )
        } else {
            "0".into()
        };
        out.push_str(&format!(
            "| {} | {} | {rate} | {} | {} | {} | {} | {} | {:.1} | {} | {:.0}s |\n",
            arm.as_str(),
            s.runs,
            s.failed,
            s.tampered,
            s.timeouts,
            s.errors,
            opt(s.cost_usd, |c| format!("${c:.2}")),
            s.requests,
            opt(s.tool_admitted, |t| format!("{:.1}k chars", t / 1000.0)),
            s.wall_secs
        ));
    }
    let pairs: Vec<Paired> = [Arm::NoHeader, Arm::NoGating, Arm::Claude]
        .into_iter()
        .filter_map(|a| paired(records, a))
        .collect();
    if !pairs.is_empty() {
        out.push_str(&format!("\n{pairs_heading}\n\nEach task's repeats are averaged first; differences are the arm minus `full`.\n\n"));
        out.push_str("| Arm | Tasks | Solve rate | Cost per task | Cheaper / dearer | Tool output admitted |\n|---|---|---|---|---|---|\n");
        for p in pairs {
            out.push_str(&format!(
                "| {} | {} | {:+.0} pts | {} | {} / {} | {} |\n",
                p.arm.as_str(),
                p.tasks,
                100.0 * p.solve_rate,
                opt(p.cost_usd, |c| format!("{c:+.3} $")),
                p.cheaper,
                p.dearer,
                opt(p.tool_admitted, |t| format!("{:+.1}k chars", t / 1000.0))
            ));
        }
    }
}

fn run_tasks(records: &[RunRecord]) -> BTreeSet<&str> {
    records.iter().map(|r| r.task.as_str()).collect()
}

/// The report as markdown. With more than one model in the records, the
/// tables repeat per model and every comparison stays within a model.
pub fn render(records: &[RunRecord]) -> String {
    let models: Vec<String> = records
        .iter()
        .map(|r| r.model.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if models.len() <= 1 {
        let mut out = format!(
            "# Ablation runs\n\n{} runs over {} tasks.\n\n",
            records.len(),
            run_tasks(records).len()
        );
        render_into(&mut out, records, "## Against `full`, task by task");
        return out;
    }
    let mut out = String::new();
    for m in &models {
        let rs: Vec<RunRecord> = records.iter().filter(|r| &r.model == m).cloned().collect();
        out.push_str(&format!(
            "## Model `{m}`\n\n{} runs over {} tasks.\n\n",
            rs.len(),
            run_tasks(&rs).len()
        ));
        render_into(&mut out, &rs, "### Against `full`, task by task");
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::Tokens;

    fn r(
        task: &str,
        arm: Arm,
        rep: u32,
        outcome: Outcome,
        cost: f64,
        tool: Option<u64>,
    ) -> RunRecord {
        RunRecord {
            task: task.into(),
            arm,
            rep,
            outcome,
            model: "claude-opus-5-5".into(),
            cost_usd: Some(cost),
            requests: 10,
            usage: Tokens::default(),
            tool_raw: tool.map(|t| t * 2),
            tool_admitted: tool,
            wall_secs: 60.0,
            detail: String::new(),
            at: 0,
        }
    }

    #[test]
    fn arms_are_summarized_and_errors_are_kept_apart() {
        let rs = vec![
            r("a", Arm::Full, 0, Outcome::Solved, 0.40, Some(10_000)),
            r("a", Arm::Full, 1, Outcome::Failed, 0.60, Some(20_000)),
            r("b", Arm::Full, 0, Outcome::Error, 0.0, None),
            r("a", Arm::Claude, 0, Outcome::Tampered, 0.30, None),
        ];
        let s = summarize(&rs);
        let full = &s[&Arm::Full];
        assert_eq!(
            (full.runs, full.solved, full.failed, full.errors),
            (3, 1, 1, 1)
        );
        assert!((full.cost_usd.unwrap() - 0.50).abs() < 1e-9);
        assert_eq!(full.tool_admitted, Some(15_000.0));
        assert_eq!(s[&Arm::Claude].tampered, 1);
        assert_eq!(s[&Arm::Claude].tool_admitted, None);
        let md = render(&rs);
        assert!(
            md.contains(
                "| full | 3 | 1 (50%) | 1 | 0 | 0 | 1 | $0.50 | 10.0 | 15.0k chars | 60s |"
            ),
            "{md}"
        );
    }

    #[test]
    fn arms_pair_with_full_on_shared_tasks_only() {
        let rs = vec![
            r("a", Arm::Full, 0, Outcome::Solved, 0.50, Some(30_000)),
            r("a", Arm::Full, 1, Outcome::Solved, 0.70, Some(30_000)),
            r("a", Arm::NoGating, 0, Outcome::Solved, 0.90, Some(60_000)),
            r("b", Arm::Full, 0, Outcome::Failed, 0.40, Some(10_000)),
            r("b", Arm::NoGating, 0, Outcome::Solved, 0.30, Some(12_000)),
            r("c", Arm::NoGating, 0, Outcome::Solved, 9.0, Some(1)),
        ];
        let p = paired(&rs, Arm::NoGating).unwrap();
        assert_eq!(p.tasks, 2);
        // a: 0.90 - 0.60, b: 0.30 - 0.40
        assert!((p.cost_usd.unwrap() - 0.10).abs() < 1e-9, "{p:?}");
        assert!((p.solve_rate - 0.5).abs() < 1e-9);
        assert_eq!((p.cheaper, p.dearer), (1, 1));
        assert_eq!(p.tool_admitted, Some(16_000.0));
        assert_eq!(paired(&rs, Arm::Full), None);
        assert_eq!(paired(&rs, Arm::Claude), None);
        assert!(
            render(&rs).contains("| no-gating | 2 | +50 pts | +0.100 $ | 1 / 1 | +16.0k chars |"),
            "{}",
            render(&rs)
        );
    }

    #[test]
    fn models_are_reported_apart_and_never_paired_across() {
        let opus = r("a", Arm::Full, 0, Outcome::Solved, 0.50, Some(30_000));
        let glm = RunRecord {
            model: "glm-5.3-flash".into(),
            ..r("a", Arm::Full, 0, Outcome::Solved, 0.05, Some(30_000))
        };
        let glm_arm = RunRecord {
            model: "glm-5.3-flash".into(),
            ..r("a", Arm::NoGating, 0, Outcome::Solved, 0.10, Some(60_000))
        };
        let rs = vec![opus, glm, glm_arm];
        let md = render(&rs);
        assert!(md.contains("## Model `glm-5.3-flash`"), "{md}");
        // The paired table under the GLM heading is GLM against GLM: the
        // Opus `full` run must not leak into it.
        assert!(md.contains("| no-gating | 1 | +0 pts | +0.050 $ |"), "{md}");
    }
}
