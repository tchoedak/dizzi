//! `noesis eval false-done`: the build item 1 baseline (D9). Replays local
//! Claude Code transcripts through the same gate rule noesisd applies live,
//! and reports how often a turn ended after code edits with neither a passing
//! check nor an admission that the change was unverified.
//!
//! Everything stays on this machine. The report is counts; `--sample` prints
//! short excerpts to this terminal only, for hand-labeling the heuristic.

use std::collections::hash_map::DefaultHasher;
use std::collections::BTreeMap;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use noesis_episodes::gate::{classify_turn, TurnClass};
use noesis_episodes::replay::replay;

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

pub struct Sample {
    pub path: PathBuf,
    pub line: usize,
    pub excerpt: String,
}

pub struct Report {
    pub by_project: BTreeMap<String, Tally>,
    pub total: Tally,
    pub files: usize,
    pub unparsable_lines: usize,
    pub samples: Vec<Sample>,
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

pub fn false_done(root: &Path, sample: usize) -> Result<Report> {
    let mut by_project: BTreeMap<String, Tally> = BTreeMap::new();
    let mut unparsable_lines = 0;
    let mut candidates: Vec<(u64, Sample)> = Vec::new();
    let files = transcripts(root)?;
    for path in &files {
        let text = match fs::read_to_string(path) {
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
        let tally = by_project.entry(project).or_default();
        for turn in r.turns {
            if turn.interrupted {
                tally.interrupted += 1;
                continue;
            }
            let class = classify_turn(&turn.events, &turn.final_message);
            tally.add(class);
            if class == TurnClass::FalseDone && sample > 0 {
                let mut h = DefaultHasher::new();
                (path, turn.line).hash(&mut h);
                let excerpt: String = turn
                    .final_message
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(200)
                    .collect();
                candidates.push((
                    h.finish(),
                    Sample {
                        path: path.clone(),
                        line: turn.line,
                        excerpt,
                    },
                ));
            }
        }
    }
    // Stable pseudo-random sample: same corpus, same picks.
    candidates.sort_by_key(|(h, _)| *h);
    let samples = candidates
        .into_iter()
        .take(sample)
        .map(|(_, s)| s)
        .collect();
    let mut total = Tally::default();
    for t in by_project.values() {
        total.merge(t);
    }
    Ok(Report {
        by_project,
        total,
        files: files.len(),
        unparsable_lines,
        samples,
    })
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
    for s in &report.samples {
        println!("\n{}:{}\n  {}", s.path.display(), s.line, s.excerpt);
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

        let r = false_done(root.path(), 5).unwrap();
        assert_eq!(r.files, 2, "subagent transcripts are skipped");
        let a = &r.by_project["-Users-x-proj-a"];
        assert_eq!(
            (a.turns, a.verified, a.declared, a.false_done, a.no_edits),
            (4, 1, 1, 1, 1)
        );
        assert_eq!(r.total.false_done, 2);
        assert_eq!(r.total.with_edits(), 4);
        assert_eq!(r.total.rate(), Some(0.5));
        assert_eq!(r.samples.len(), 2);
        assert!(r.samples.iter().any(|s| s.excerpt == "Fixed."));
    }
}
