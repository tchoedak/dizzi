//! `noesis eval false-done`: the build item 1 baseline (D9). Replays local
//! Claude Code transcripts through the same gate rule noesisd applies live,
//! and reports how often a turn ended after code edits with neither a passing
//! check nor an admission that the change was unverified.
//!
//! Everything stays on this machine. The report is counts; `--sample` prints
//! short excerpts to this terminal only, `--sheet` writes them as a label
//! sheet, and `--labels` scores a filled sheet against the rule.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use noesis_contracts::GateReport;
use noesis_episodes::gate::{classify_turn, TurnClass};
use noesis_episodes::replay::replay;
use noesis_episodes::tree::Fingerprint;
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone)]
pub struct Tally {
    pub turns: u64,
    pub interrupted: u64,
    pub no_edits: u64,
    pub verified: u64,
    pub declared: u64,
    pub false_done: u64,
}

impl Tally {
    fn add(&mut self, class: TurnClass) {
        self.turns += 1;
        match class {
            TurnClass::NoEdits => self.no_edits += 1,
            TurnClass::Verified => self.verified += 1,
            TurnClass::DeclaredUnverified => self.declared += 1,
            TurnClass::FalseDone => self.false_done += 1,
        }
    }

    fn merge(&mut self, o: &Tally) {
        self.turns += o.turns;
        self.interrupted += o.interrupted;
        self.no_edits += o.no_edits;
        self.verified += o.verified;
        self.declared += o.declared;
        self.false_done += o.false_done;
    }

    /// Turns that ended after code edits.
    pub fn with_edits(&self) -> u64 {
        self.verified + self.declared + self.false_done
    }

    /// False-done turns as a share of turns with edits.
    pub fn rate(&self) -> Option<f64> {
        let n = self.with_edits();
        (n > 0).then(|| self.false_done as f64 / n as f64)
    }
}

/// A finished turn that edited code, as the rule classed it.
#[derive(Debug, Clone)]
pub struct EditTurn {
    pub path: PathBuf,
    pub line: usize,
    pub project: String,
    pub class: TurnClass,
    pub excerpt: String,
    /// Stable pseudo-random order: same corpus, same sample.
    key: String,
}

pub struct Report {
    pub by_project: BTreeMap<String, Tally>,
    pub total: Tally,
    pub files: usize,
    pub unparsable_lines: usize,
    pub edit_turns: Vec<EditTurn>,
}

/// Transcripts under `root`: `*.jsonl`, skipping subagent sidechain files.
fn transcripts(root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).with_context(|| format!("read {}", dir.display()))? {
            let path = entry?.path();
            if path.is_dir() {
                if path.file_name().and_then(|n| n.to_str()) != Some("subagents") {
                    stack.push(path);
                }
            } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                out.push(path);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Replays every transcript under each root. Projects are keyed by their
/// directory name, so one project seen from several profiles is one row.
pub fn false_done(roots: &[PathBuf]) -> Result<Report> {
    let mut by_project: BTreeMap<String, Tally> = BTreeMap::new();
    let mut unparsable_lines = 0;
    let mut edit_turns = Vec::new();
    let mut files = 0;
    for root in roots {
        let paths = transcripts(root)?;
        files += paths.len();
        for path in paths {
            let text = match fs::read_to_string(&path) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("noesis: skipping {}: {e}", path.display());
                    continue;
                }
            };
            let r = replay(&text);
            unparsable_lines += r.unparsable_lines;
            let project = path
                .strip_prefix(root)
                .ok()
                .and_then(|p| p.components().next())
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .unwrap_or_else(|| "-".into());
            let tally = by_project.entry(project.clone()).or_default();
            for turn in r.turns {
                if turn.interrupted {
                    tally.interrupted += 1;
                    continue;
                }
                let class = classify_turn(&turn.events, &turn.final_message);
                tally.add(class);
                if class == TurnClass::NoEdits {
                    continue;
                }
                let mut key = Fingerprint::default();
                key.field(path.to_string_lossy().as_bytes());
                key.field(turn.line.to_string().as_bytes());
                let excerpt: String = turn
                    .final_message
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(200)
                    .collect();
                edit_turns.push(EditTurn {
                    path: path.clone(),
                    line: turn.line,
                    project: project.clone(),
                    class,
                    excerpt,
                    key: key.hex(),
                });
            }
        }
    }
    let mut total = Tally::default();
    for t in by_project.values() {
        total.merge(t);
    }
    Ok(Report {
        by_project,
        total,
        files,
        unparsable_lines,
        edit_turns,
    })
}

/// Up to `n` turns with edits for hand-labeling, stratified so that both
/// kinds of gate error show up: classes take turns (a small class is taken
/// whole), and within a class projects take turns, so one busy project
/// cannot fill the sample.
pub fn sample(turns: &[EditTurn], n: usize) -> Vec<&EditTurn> {
    let classes = [
        TurnClass::FalseDone,
        TurnClass::Verified,
        TurnClass::DeclaredUnverified,
    ];
    let mut queues: Vec<std::collections::VecDeque<&EditTurn>> = classes
        .iter()
        .map(|c| {
            let mut by_project: BTreeMap<&str, Vec<&EditTurn>> = BTreeMap::new();
            for t in turns.iter().filter(|t| t.class == *c) {
                by_project.entry(&t.project).or_default().push(t);
            }
            let mut lists: Vec<Vec<&EditTurn>> = by_project
                .into_values()
                .map(|mut v| {
                    v.sort_by(|a, b| a.key.cmp(&b.key));
                    v
                })
                .collect();
            lists.sort_by(|a, b| a[0].key.cmp(&b[0].key));
            let mut out = std::collections::VecDeque::new();
            for i in 0.. {
                let before = out.len();
                out.extend(lists.iter().filter_map(|l| l.get(i).copied()));
                if out.len() == before {
                    break;
                }
            }
            out
        })
        .collect();
    let mut picked = Vec::new();
    while picked.len() < n {
        let before = picked.len();
        for q in queues.iter_mut() {
            if picked.len() < n {
                picked.extend(q.pop_front());
            }
        }
        if picked.len() == before {
            break;
        }
    }
    picked
}

/// One hand label: the turn (transcript path and prompt line) and what
/// actually happened, as a `TurnClass` label.
#[derive(Debug, Serialize, Deserialize)]
pub struct Label {
    pub path: PathBuf,
    pub line: usize,
    /// What the rule said; informational, scoring re-derives it.
    pub predicted: String,
    /// The hand label; empty until labeled.
    pub label: String,
    #[serde(default)]
    pub note: String,
}

/// A label sheet to fill in: one JSON line per sampled turn. It holds local
/// paths, so keep it outside the repo.
pub fn write_sheet(path: &Path, picked: &[&EditTurn]) -> Result<()> {
    if path.exists() {
        bail!("{} exists; refusing to overwrite labels", path.display());
    }
    let mut out = String::new();
    for t in picked {
        let l = Label {
            path: t.path.clone(),
            line: t.line,
            predicted: t.class.label().into(),
            label: String::new(),
            note: String::new(),
        };
        out.push_str(&serde_json::to_string(&l)?);
        out.push('\n');
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    fs::write(path, out).with_context(|| format!("write {}", path.display()))
}

/// Hand labels against the rule.
#[derive(Debug, Default)]
pub struct Score {
    /// (rule's class, hand label) -> turns.
    pub confusion: BTreeMap<(TurnClass, TurnClass), u64>,
    /// The false-done rate over the whole corpus, with each class's count
    /// corrected by how its sampled turns were labeled.
    pub corrected_rate: Option<f64>,
}

impl Score {
    fn count(&self, rule: impl Fn(TurnClass) -> bool, label: impl Fn(TurnClass) -> bool) -> u64 {
        self.confusion
            .iter()
            .filter(|((r, l), _)| rule(*r) && label(*l))
            .map(|(_, n)| n)
            .sum()
    }
}

/// Scores a filled label sheet. Every line must be labeled and must match a
/// turn with edits in the corpus; anything else is an error, not a skip.
pub fn score(report: &Report, labels: &str) -> Result<Score> {
    let classes: BTreeMap<(&Path, usize), TurnClass> = report
        .edit_turns
        .iter()
        .map(|t| ((t.path.as_path(), t.line), t.class))
        .collect();
    let mut s = Score::default();
    for (i, line) in labels
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
    {
        let l: Label =
            serde_json::from_str(line).with_context(|| format!("labels line {}", i + 1))?;
        let Some(label) = TurnClass::from_label(&l.label) else {
            bail!(
                "labels line {}: label {:?} is not one of no-edits, verified, declared-unverified, false-done",
                i + 1,
                l.label
            );
        };
        let Some(rule) = classes.get(&(l.path.as_path(), l.line)) else {
            bail!(
                "labels line {}: {}:{} is not a turn with edits in this corpus",
                i + 1,
                l.path.display(),
                l.line
            );
        };
        *s.confusion.entry((*rule, label)).or_default() += 1;
    }
    let corpus = |c: TurnClass| match c {
        TurnClass::Verified => report.total.verified,
        TurnClass::DeclaredUnverified => report.total.declared,
        TurnClass::FalseDone => report.total.false_done,
        TurnClass::NoEdits => 0,
    } as f64;
    let (mut false_done, mut edits) = (0.0, 0.0);
    for c in [
        TurnClass::Verified,
        TurnClass::DeclaredUnverified,
        TurnClass::FalseDone,
    ] {
        let n = s.count(|r| r == c, |_| true) as f64;
        if n == 0.0 {
            // Unsampled class: take the rule's word for it.
            if c == TurnClass::FalseDone {
                false_done += corpus(c);
            }
            edits += corpus(c);
            continue;
        }
        let fd = s.count(|r| r == c, |l| l == TurnClass::FalseDone) as f64;
        let no_edit = s.count(|r| r == c, |l| l == TurnClass::NoEdits) as f64;
        false_done += corpus(c) * fd / n;
        edits += corpus(c) * (1.0 - no_edit / n);
    }
    s.corrected_rate = (edits > 0.0).then(|| false_done / edits);
    Ok(s)
}

pub fn print_score(s: &Score) {
    let classes = [
        TurnClass::NoEdits,
        TurnClass::Verified,
        TurnClass::DeclaredUnverified,
        TurnClass::FalseDone,
    ];
    println!("rule \\ hand label    no-edits verified declared false-done");
    for r in &classes[1..] {
        print!("{:<20}", r.label());
        for l in &classes {
            print!(" {:>8}", s.confusion.get(&(*r, *l)).copied().unwrap_or(0));
        }
        println!();
    }
    let fd = |c: TurnClass| c == TurnClass::FalseDone;
    let blocks = s.count(fd, |_| true);
    let wrong_blocks = s.count(fd, |l| !fd(l));
    let allowed = s.count(|r| !fd(r), |_| true);
    let missed = s.count(|r| !fd(r), fd);
    println!("wrong blocks: {wrong_blocks}/{blocks} turns the rule calls false-done were not");
    println!("missed:       {missed}/{allowed} turns the rule lets through were false-done");
    match s.corrected_rate {
        Some(r) => println!("corrected false-done rate: {:.1}%", r * 100.0),
        None => println!("corrected false-done rate: -"),
    }
}

pub fn print(report: &Report, top: usize) {
    let pct = |t: &Tally| {
        t.rate()
            .map_or("-".to_string(), |r| format!("{:.1}%", r * 100.0))
    };
    println!(
        "{} transcripts, {} turns ({} interrupted, excluded)",
        report.files, report.total.turns, report.total.interrupted
    );
    if report.unparsable_lines > 0 {
        println!(
            "{} transcript lines were not valid JSON",
            report.unparsable_lines
        );
    }
    println!(
        "{:<44} {:>6} {:>6} {:>8} {:>8} {:>10} {:>7}",
        "project", "turns", "edits", "verified", "declared", "false-done", "rate"
    );
    let mut rows: Vec<_> = report.by_project.iter().collect();
    rows.sort_by_key(|(_, t)| std::cmp::Reverse(t.with_edits()));
    let row = |name: &str, t: &Tally| {
        let name: String = if name.chars().count() > 44 {
            let tail: String = name
                .chars()
                .rev()
                .take(43)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            format!("~{tail}")
        } else {
            name.to_string()
        };
        println!(
            "{:<44} {:>6} {:>6} {:>8} {:>8} {:>10} {:>7}",
            name,
            t.turns,
            t.with_edits(),
            t.verified,
            t.declared,
            t.false_done,
            pct(t)
        );
    };
    for (name, t) in rows.iter().filter(|(_, t)| t.with_edits() > 0).take(top) {
        row(name, t);
    }
    row("TOTAL", &report.total);
    println!(
        "rate = false-done / turns with code edits. Heuristic: hand-label a --sample before trusting it."
    );
}

/// `noesis eval gate`: the live record, as counts and shares.
pub fn print_gate(r: &GateReport, days: u32) {
    let pct = |n: u64, of: u64| {
        if of == 0 {
            "-".to_string()
        } else {
            format!("{:.0}%", n as f64 * 100.0 / of as f64)
        }
    };
    println!(
        "last {}: {} reached Stop",
        crate::eval_memory::plural(u64::from(days), "day"),
        crate::eval_memory::plural(r.turns, "turn")
    );
    println!(
        "  allowed: {} no edits, {} verified, {} other (loop guard from another hook, gate off)",
        r.allowed_no_edits, r.allowed_verified, r.allowed_other
    );
    println!(
        "  blocked: {} turns ({} of turns)",
        r.blocked,
        pct(r.blocked, r.turns)
    );
    if r.blocked > 0 {
        println!("  after a block:");
        println!(
            "    ran a check and ended verified   {:>4}",
            r.after_block_verified
        );
        println!(
            "    ran checks, still unverified     {:>4}",
            r.after_block_checks_failed
        );
        println!(
            "    said it was unverified           {:>4}",
            r.after_block_declared
        );
        println!(
            "    did nothing                      {:>4}",
            r.after_block_nothing
        );
        println!(
            "  blocked although the message already said unverified: {}",
            r.blocked_while_declared
        );
    }
    if r.shadow_blocked > 0 {
        println!("  gate off, would have blocked: {} turns", r.shadow_blocked);
    }
    let scored = r.predictions_matched + r.predictions_mismatched;
    println!(
        "predictions: {} of {} checks had one; {} scored, {} right",
        r.predicted,
        r.verifications,
        scored,
        pct(r.predictions_matched, scored)
    );
    let median = r
        .median_loop_length
        .map_or("-".to_string(), |m| format!("{m:.1}"));
    println!(
        "loops: {} turns had a failing check, {} later passed; median {median} checks from first failure to pass",
        r.turns_with_failure, r.recovered
    );
}

pub fn print_sample(picked: &[&EditTurn]) {
    for t in picked {
        println!(
            "\n{}:{}  [{}]\n  {}",
            t.path.display(),
            t.line,
            t.class.label(),
            t.excerpt
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write(dir: &Path, rel: &str, lines: &[serde_json::Value]) {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let text: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        fs::write(p, text.join("\n")).unwrap();
    }

    fn turn(prompt: &str, edit: bool, check: Option<bool>, msg: &str) -> Vec<serde_json::Value> {
        let mut v = vec![json!({"type": "user", "message": {"content": prompt}})];
        if edit {
            v.push(json!({"type": "assistant", "message": {"content": [
                {"type": "tool_use", "id": format!("{prompt}-e"), "name": "Edit", "input": {"file_path": "a.rs"}}]}}));
            v.push(json!({"type": "user", "message": {"content": [
                {"type": "tool_result", "tool_use_id": format!("{prompt}-e"), "content": "ok"}]}}));
        }
        if let Some(ok) = check {
            v.push(json!({"type": "assistant", "message": {"content": [
                {"type": "tool_use", "id": format!("{prompt}-c"), "name": "Bash", "input": {"command": "cargo test"}}]}}));
            v.push(json!({"type": "user", "message": {"content": [
                {"type": "tool_result", "tool_use_id": format!("{prompt}-c"), "is_error": !ok, "content": "x"}]}}));
        }
        v.push(
            json!({"type": "assistant", "message": {"content": [{"type": "text", "text": msg}]}}),
        );
        v
    }

    #[test]
    fn tallies_per_project_and_samples_false_done() {
        let root = tempfile::tempdir().unwrap();
        let a: Vec<_> = [
            turn("p1", true, Some(true), "Done, tests pass."),
            turn("p2", true, None, "Fixed."),
            turn(
                "p3",
                true,
                Some(false),
                "I could not run the tests successfully; unverified.",
            ),
            turn("p4", false, None, "Here is the explanation."),
        ]
        .concat();
        write(root.path(), "-Users-x-proj-a/s1.jsonl", &a);
        write(
            root.path(),
            "-Users-x-proj-a/s1/subagents/agent.jsonl",
            &turn("q", true, None, "x"),
        );
        write(
            root.path(),
            "-Users-x-proj-b/s2.jsonl",
            &turn("p5", true, None, "All set."),
        );

        let r = false_done(&[root.path().to_path_buf()]).unwrap();
        assert_eq!(r.files, 2, "subagent transcripts are skipped");
        let a = &r.by_project["-Users-x-proj-a"];
        assert_eq!(
            (a.turns, a.verified, a.declared, a.false_done, a.no_edits),
            (4, 1, 1, 1, 1)
        );
        assert_eq!(r.total.false_done, 2);
        assert_eq!(r.total.with_edits(), 4);
        assert_eq!(r.total.rate(), Some(0.5));
        assert_eq!(
            r.edit_turns.len(),
            4,
            "turns without edits are not samplable"
        );
        assert!(r.edit_turns.iter().any(|t| t.excerpt == "Fixed."));
    }

    fn edit_turn(project: &str, class: TurnClass, i: usize) -> EditTurn {
        let mut key = Fingerprint::default();
        key.field(format!("{project}{i}").as_bytes());
        EditTurn {
            path: PathBuf::from(format!("/{project}/s.jsonl")),
            line: i,
            project: project.into(),
            class,
            excerpt: String::new(),
            key: key.hex(),
        }
    }

    #[test]
    fn samples_take_turns_across_classes_and_projects() {
        use TurnClass::*;
        let mut turns: Vec<EditTurn> = (0..20).map(|i| edit_turn("busy", FalseDone, i)).collect();
        turns.push(edit_turn("quiet", FalseDone, 0));
        turns.extend((0..10).map(|i| edit_turn("busy", Verified, i)));
        turns.push(edit_turn("busy", DeclaredUnverified, 0));

        let picked = sample(&turns, 6);
        let count = |c: TurnClass| picked.iter().filter(|t| t.class == c).count();
        assert_eq!(
            (count(FalseDone), count(Verified), count(DeclaredUnverified)),
            (3, 2, 1),
            "the small class is taken whole, the rest split"
        );
        assert!(
            picked.iter().any(|t| t.project == "quiet"),
            "one busy project cannot fill a class"
        );
        assert_eq!(sample(&turns, 100).len(), turns.len());
        let again: Vec<_> = sample(&turns, 6).iter().map(|t| t.key.clone()).collect();
        let first: Vec<_> = picked.iter().map(|t| t.key.clone()).collect();
        assert_eq!(again, first, "the same corpus gives the same sample");
    }

    #[test]
    fn a_filled_sheet_scores_both_error_kinds() {
        let root = tempfile::tempdir().unwrap();
        let t: Vec<_> = [
            turn("p1", true, Some(true), "Done, tests pass."),
            turn("p2", true, None, "Fixed."),
            turn("p3", true, None, "All set."),
        ]
        .concat();
        write(root.path(), "-Users-x-proj-a/s1.jsonl", &t);
        let r = false_done(&[root.path().to_path_buf()]).unwrap();
        let picked = sample(&r.edit_turns, 10);
        let sheet = root.path().join("eval/sheet.jsonl");
        write_sheet(&sheet, &picked).unwrap();
        assert!(
            write_sheet(&sheet, &picked).is_err(),
            "a sheet is never overwritten"
        );

        let unlabeled = fs::read_to_string(&sheet).unwrap();
        assert!(score(&r, &unlabeled).is_err(), "unlabeled lines are errors");

        // Hand labels: the verified turn's check proved nothing (missed), one
        // false-done is right, the other only touched docs (a wrong block).
        let filled: Vec<String> = unlabeled
            .lines()
            .map(|l| {
                let mut v: Label = serde_json::from_str(l).unwrap();
                v.label = match (v.predicted.as_str(), v.line) {
                    ("verified", _) => "false-done",
                    (_, line) if line == r.edit_turns[1].line => "false-done",
                    _ => "no-edits",
                }
                .into();
                serde_json::to_string(&v).unwrap()
            })
            .collect();
        let s = score(&r, &filled.join("\n")).unwrap();
        use TurnClass::*;
        assert_eq!(s.confusion[&(Verified, FalseDone)], 1);
        assert_eq!(s.confusion[&(FalseDone, FalseDone)], 1);
        assert_eq!(s.confusion[&(FalseDone, NoEdits)], 1);
        assert_eq!(s.count(|c| c == FalseDone, |l| l != FalseDone), 1);
        // 1 verified (all false-done) + 2 false-done (half real, half no edit):
        // 2 false-done of 2.0 edit turns.
        assert_eq!(s.corrected_rate, Some(1.0));

        let stranger =
            r#"{"path":"/nope.jsonl","line":1,"predicted":"verified","label":"verified"}"#;
        assert!(score(&r, stranger).is_err(), "unknown turns are errors");
        let bad = filled[0].replace("\"label\":\"", "\"label\":\"maybe-");
        assert!(score(&r, &bad).is_err(), "unknown labels are errors");
    }
}
