//! OutputGate (inspiration 8.2 sensory gating, 8.3 habituation): what of a
//! tool's output enters the conversation. Pure; it remembers what the model
//! has already been shown this session.
//!
//! The history is never pruned, so anything the model saw earlier is still
//! above in the conversation. That is what makes these rules safe:
//! - **A repeat read** of a file range whose content has not changed becomes
//!   a pointer to the earlier read.
//! - **A rerun** of the same command shows only the lines that changed from
//!   its previous run (durations aside), plus its last lines and exit status.
//! - **A flood** of near-identical lines in one output (differing only in
//!   numbers) is collapsed to its first and last lines.
//!
//! Only the model's copy is gated: dizzid, the evidence gate and the
//! workspace header see the raw output. `full_output: true` on a call
//! passes it through whole. Ablation: `dizzi run --no-gating`.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

/// A gated version must save at least this many characters, or the raw
/// output passes: small outputs are not worth a note.
pub const MIN_SAVING: usize = 200;
/// Consecutive near-identical lines that make a flood.
pub const FLOOD_RUN: usize = 5;
/// A rerun's last lines, always shown: its summary and exit status.
pub const KEEP_LAST: usize = 3;
/// Successful command outputs larger than this may be referenced by fingerprint.
pub const REPEAT_OUTPUT_MIN_CHARS: usize = 1_000;
const REPEAT_OUTPUT_HISTORY: usize = 32;
const REPEAT_OUTPUT_LABEL_CHARS: usize = 120;

const FULL: &str = "pass full_output: true to see all of it";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    RepeatRead,
    RepeatRun,
    RepeatOutput,
    Flood,
}

impl Rule {
    pub fn as_str(self) -> &'static str {
        match self {
            Rule::RepeatRead => "repeat-read",
            Rule::RepeatRun => "repeat-run",
            Rule::RepeatOutput => "repeat-output",
            Rule::Flood => "flood",
        }
    }
}

/// What enters the conversation for one call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admitted {
    pub content: String,
    /// The rule that changed it; `None` when the output passed whole.
    pub rule: Option<Rule>,
}

/// Characters of tool output: as produced, and as admitted (the metric for
/// 8.2: tool output admitted per task).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GateStats {
    pub raw: u64,
    pub admitted: u64,
    pub gated_calls: u64,
}

/// A read: the file, its offset and its limit.
type ReadKey = (String, Option<u64>, Option<u64>);

#[derive(Debug, Clone)]
struct SeenOutput {
    command_hash: u64,
    command: String,
    step: u32,
    chars: usize,
}

#[derive(Debug, Default)]
pub struct OutputGate {
    /// (file, offset, limit) -> (content hash, request it was shown at).
    reads: HashMap<ReadKey, (u64, u32)>,
    /// command -> (its cleaned output, request it ran at).
    runs: HashMap<String, (String, u32)>,
    /// Fingerprint -> the first successful call that showed this large output.
    outputs: HashMap<u64, SeenOutput>,
    output_order: VecDeque<u64>,
    pub stats: GateStats,
}

impl OutputGate {
    /// Gates one call's output. `name` and `input` are the model's call;
    /// `file` is the resolved path for file tools.
    pub fn admit(
        &mut self,
        step: u32,
        name: &str,
        input: &Value,
        file: Option<&str>,
        content: &str,
        is_error: bool,
    ) -> Admitted {
        let full = input["full_output"].as_bool() == Some(true);
        let a = match name {
            "read_file" if !is_error => self.read(step, input, file, content, full),
            "bash" => self.run(step, input, content, full, is_error),
            _ => pass(content),
        };
        self.stats.raw += content.chars().count() as u64;
        self.stats.admitted += a.content.chars().count() as u64;
        if a.rule.is_some() {
            self.stats.gated_calls += 1;
        }
        a
    }

    fn read(
        &mut self,
        step: u32,
        input: &Value,
        file: Option<&str>,
        content: &str,
        full: bool,
    ) -> Admitted {
        let key = (
            file.unwrap_or_else(|| input["path"].as_str().unwrap_or_default())
                .to_string(),
            input["offset"].as_u64(),
            input["limit"].as_u64(),
        );
        let hash = hash(content);
        let seen = self.reads.insert(key, (hash, step));
        match seen {
            Some((h, at)) if h == hash && !full => worth(
                content,
                format!(
                    "[unchanged since you read this file ({}); that read is still above in this conversation; {FULL}]",
                    ago(step, at)
                ),
                Rule::RepeatRead,
            ),
            _ => pass(content),
        }
    }

    fn run(
        &mut self,
        step: u32,
        input: &Value,
        content: &str,
        full: bool,
        is_error: bool,
    ) -> Admitted {
        let command = input["command"].as_str().unwrap_or_default().to_string();
        let cleaned = collapse_floods(&strip_terminal(content));
        let previous = self.runs.insert(command.clone(), (cleaned.clone(), step));
        if full {
            if !is_error {
                self.remember_output(&command, step, &cleaned);
            }
            return pass(content);
        }
        if let Some((before, at)) = previous {
            if let Some(d) = diff_runs(&before, &cleaned, &ago(step, at)) {
                let a = worth(content, d, Rule::RepeatRun);
                if a.rule.is_some() {
                    return a;
                }
            }
        }
        if !is_error {
            if let Some(a) = self.repeat_output(step, &command, content, &cleaned) {
                return a;
            }
            // Fingerprinted by its cleaned content, so an output whose floods
            // were folded still matches a later identical one.
            self.remember_output(&command, step, &cleaned);
        }
        if cleaned != content {
            return worth(content, cleaned, Rule::Flood);
        }
        pass(content)
    }

    fn repeat_output(
        &mut self,
        step: u32,
        command: &str,
        content: &str,
        cleaned: &str,
    ) -> Option<Admitted> {
        let chars = cleaned.chars().count();
        if chars < REPEAT_OUTPUT_MIN_CHARS {
            return None;
        }
        let fingerprint = hash(cleaned);
        if let Some(previous) = self.outputs.get(&fingerprint) {
            if previous.command_hash != hash(command) {
                let gated = format!(
                    "[output identical to `{}` {} ({} chars); first and last 3 lines below; {FULL}]\n{}",
                    previous.command,
                    ago(step, previous.step),
                    format_chars(previous.chars),
                    first_and_last_lines(cleaned, KEEP_LAST),
                );
                let admitted = worth(content, gated, Rule::RepeatOutput);
                if admitted.rule.is_some() {
                    return Some(admitted);
                }
            }
        }
        None
    }

    fn remember_output(&mut self, command: &str, step: u32, content: &str) {
        let chars = content.chars().count();
        if chars < REPEAT_OUTPUT_MIN_CHARS {
            return;
        }
        let fingerprint = hash(content);
        if self.outputs.contains_key(&fingerprint) {
            return;
        }
        self.outputs.insert(
            fingerprint,
            SeenOutput {
                command_hash: hash(command),
                command: compact_label(command),
                step,
                chars,
            },
        );
        self.output_order.push_back(fingerprint);
        while self.output_order.len() > REPEAT_OUTPUT_HISTORY {
            if let Some(oldest) = self.output_order.pop_front() {
                self.outputs.remove(&oldest);
            }
        }
    }
}

fn format_chars(chars: usize) -> String {
    if chars >= 1_000 {
        format!("{:.1}k", chars as f64 / 1_000.0)
    } else {
        chars.to_string()
    }
}

fn compact_label(command: &str) -> String {
    let one_line = command.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= REPEAT_OUTPUT_LABEL_CHARS {
        return one_line;
    }
    let mut short: String = one_line
        .chars()
        .take(REPEAT_OUTPUT_LABEL_CHARS - 1)
        .collect();
    short.push('…');
    short
}

fn first_and_last_lines(output: &str, keep: usize) -> String {
    let lines: Vec<_> = output.lines().collect();
    if lines.len() <= keep * 2 {
        return lines.join("\n");
    }
    lines
        .iter()
        .take(keep)
        .chain(lines.iter().skip(lines.len() - keep))
        .copied()
        .collect::<Vec<_>>()
        .join("\n")
}

fn pass(content: &str) -> Admitted {
    Admitted {
        content: content.to_string(),
        rule: None,
    }
}

/// The gated version if it saves enough, else the raw output.
fn worth(raw: &str, gated: String, rule: Rule) -> Admitted {
    if raw.chars().count() >= gated.chars().count() + MIN_SAVING {
        Admitted {
            content: gated,
            rule: Some(rule),
        }
    } else {
        pass(raw)
    }
}

fn ago(step: u32, at: u32) -> String {
    match step.saturating_sub(at) {
        0 => "earlier in this request".into(),
        1 => "1 request ago".into(),
        n => format!("{n} requests ago"),
    }
}

fn hash(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

/// Terminal control: ANSI escapes go, and a line redrawn with `\r` keeps
/// only what was drawn last (progress bars).
pub fn strip_terminal(s: &str) -> String {
    static ANSI: OnceLock<Regex> = OnceLock::new();
    let ansi = ANSI.get_or_init(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").expect("ansi regex"));
    let s = ansi.replace_all(s, "");
    s.split('\n')
        .map(|l| {
            let l = l.strip_suffix('\r').unwrap_or(l);
            l.rsplit('\r').next().unwrap_or(l)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A line with its numbers masked: lines differing only in counts, ids or
/// sizes are near-identical.
fn shape(line: &str) -> String {
    static NUM: OnceLock<Regex> = OnceLock::new();
    let num = NUM.get_or_init(|| Regex::new(r"\d+").expect("number regex"));
    num.replace_all(line, "#").into_owned()
}

/// A line with what changes on every run masked, so a rerun's noise is not
/// news: durations, long numbers (timestamps, pids), hex ids (build hashes)
/// and temporary names. Small numbers, such as counts and line numbers, stay:
/// a change there is news.
fn timeless(line: &str) -> String {
    static VOLATILE: OnceLock<Regex> = OnceLock::new();
    let v = VOLATILE.get_or_init(|| {
        Regex::new(concat!(
            r"\b\d+(\.\d+)?\s?(ns|µs|us|ms|s|m|min)\b",
            r"|\b\d{7,}\b",
            r"|\b[0-9a-f]{12,}\b",
            r"|\.tmp[A-Za-z0-9]{6}\b",
            r"|\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b",
        ))
        .expect("volatile regex")
    });
    v.replace_all(line, "<v>").into_owned()
}

/// Runs of `FLOOD_RUN` or more near-identical lines keep their first two and
/// last line.
pub fn collapse_floods(s: &str) -> String {
    let lines: Vec<&str> = s.split('\n').collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let key = shape(lines[i]);
        let mut j = i + 1;
        while j < lines.len() && shape(lines[j]) == key && !lines[j].trim().is_empty() {
            j += 1;
        }
        let run = j - i;
        if run >= FLOOD_RUN && !lines[i].trim().is_empty() {
            out.push(lines[i].to_string());
            out.push(lines[i + 1].to_string());
            out.push(format!("[... {} similar lines; {FULL}]", run - 3));
            out.push(lines[j - 1].to_string());
        } else {
            out.extend(lines[i..j].iter().map(|l| l.to_string()));
        }
        i = j;
    }
    out.join("\n")
}

/// A rerun against its previous run: the lines that are new, runs of
/// unchanged lines folded to a count, and the last `KEEP_LAST` lines kept
/// whole. `None` when there is nothing unchanged to fold.
pub fn diff_runs(before: &str, after: &str, ago: &str) -> Option<String> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    for l in before.split('\n') {
        *seen.entry(timeless(l)).or_default() += 1;
    }
    let lines: Vec<&str> = after.split('\n').collect();
    let keep_from = lines.len().saturating_sub(KEEP_LAST);
    let mut out = vec![format!(
        "[a rerun of this command, which ran {ago}: lines unchanged from that run are folded; {FULL}]"
    )];
    let (mut folded, mut total_folded, mut novel) = (0usize, 0usize, 0usize);
    let flush = |out: &mut Vec<String>, folded: &mut usize| {
        if *folded > 0 {
            out.push(format!("[... {} lines unchanged]", *folded));
            *folded = 0;
        }
    };
    for (i, l) in lines.iter().enumerate() {
        let unchanged = match seen.get_mut(&timeless(l)) {
            Some(n) if *n > 0 => {
                *n -= 1;
                true
            }
            _ => false,
        };
        if i >= keep_from {
            flush(&mut out, &mut folded);
            out.push(l.to_string());
        } else if unchanged {
            folded += 1;
            total_folded += 1;
        } else {
            flush(&mut out, &mut folded);
            out.push(l.to_string());
            novel += 1;
        }
    }
    if total_folded == 0 {
        return None;
    }
    if novel == 0 {
        out[0] = format!(
            "[the same output as this command's run {ago} (timings aside), but for its last lines below; {FULL}]"
        );
        out.retain(|l| !l.starts_with("[... "));
    }
    Some(out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn bash(command: &str) -> Value {
        json!({"command": command, "timeout_secs": null, "full_output": null})
    }

    fn test_output(results: &[(&str, &str)], secs: &str, summary: &str) -> String {
        let mut s = String::from("   Compiling dizzi v0.1.0\n    Finished test profile in ");
        s.push_str(secs);
        s.push_str("s\n     Running unittests src/lib.rs\n");
        for (name, r) in results {
            s.push_str(&format!("test {name} ... {r}\n"));
        }
        s.push_str(&format!("\n{summary}\n[exit 0]"));
        s
    }

    fn many(n: usize, fail: Option<usize>) -> Vec<(String, &'static str)> {
        (0..n)
            .map(|i| {
                (
                    format!("tests::case_{}_checks_the_thing", letters(i)),
                    if Some(i) == fail { "FAILED" } else { "ok" },
                )
            })
            .collect()
    }

    /// Distinct names that differ in letters, not numbers, as real test
    /// names do (names differing only in a number are a flood).
    fn letters(i: usize) -> String {
        let a = |n: usize| char::from(b'a' + (n % 26) as u8);
        format!("{}{}", a(i / 26), a(i))
    }

    fn as_refs<'a>(v: &'a [(String, &'static str)]) -> Vec<(&'a str, &'a str)> {
        v.iter().map(|(a, b)| (a.as_str(), *b)).collect()
    }

    #[test]
    fn a_repeat_read_of_unchanged_content_points_back_and_a_change_passes() {
        let mut g = OutputGate::default();
        let input = json!({"path": "src/a.rs", "offset": null, "limit": null, "full_output": null});
        let text = "     1\tfn a() {}\n".repeat(40);
        let first = g.admit(1, "read_file", &input, Some("/w/src/a.rs"), &text, false);
        assert_eq!((first.content.as_str(), first.rule), (text.as_str(), None));
        let again = g.admit(3, "read_file", &input, Some("/w/src/a.rs"), &text, false);
        assert_eq!(again.rule, Some(Rule::RepeatRead));
        assert!(
            again.content.contains("2 requests ago") && again.content.contains("full_output"),
            "{}",
            again.content
        );
        // Changed content, another range, or full_output: the read passes.
        let changed = text.replace("a()", "b()");
        assert_eq!(
            g.admit(4, "read_file", &input, Some("/w/src/a.rs"), &changed, false)
                .rule,
            None
        );
        let range = json!({"path": "src/a.rs", "offset": 1, "limit": 10, "full_output": null});
        assert_eq!(
            g.admit(5, "read_file", &range, Some("/w/src/a.rs"), &changed, false)
                .rule,
            None
        );
        let full = json!({"path": "src/a.rs", "offset": null, "limit": null, "full_output": true});
        assert_eq!(
            g.admit(6, "read_file", &full, Some("/w/src/a.rs"), &changed, false)
                .rule,
            None
        );
        assert_eq!(g.stats.gated_calls, 1);
        assert!(g.stats.raw > g.stats.admitted);
    }

    #[test]
    fn a_rerun_shows_only_what_changed_and_always_its_summary() {
        let mut g = OutputGate::default();
        let ok = many(60, None);
        let one_fails = many(60, Some(17));
        let first = test_output(
            &as_refs(&ok),
            "4.20",
            "test result: ok. 60 passed; 0 failed",
        );
        let second = test_output(
            &as_refs(&one_fails),
            "3.91",
            "test result: FAILED. 59 passed; 1 failed",
        );
        assert_eq!(
            g.admit(1, "bash", &bash("cargo test"), None, &first, false)
                .rule,
            None
        );
        let a = g.admit(2, "bash", &bash("cargo test"), None, &second, true);
        assert_eq!(a.rule, Some(Rule::RepeatRun), "{}", a.content);
        let c = &a.content;
        assert!(
            c.contains(&format!(
                "test tests::case_{}_checks_the_thing ... FAILED",
                letters(17)
            )),
            "{c}"
        );
        assert!(
            !c.contains(&format!("case_{}_checks_the_thing ... ok", letters(16))),
            "{c}"
        );
        assert!(
            c.contains("test result: FAILED. 59 passed; 1 failed") && c.ends_with("[exit 0]"),
            "{c}"
        );
        assert!(
            c.contains("lines unchanged]") && c.contains("1 request ago"),
            "{c}"
        );
        // The timing line changed only in its duration: not news.
        assert!(!c.contains("Finished test profile"), "{c}");
    }

    #[test]
    fn an_identical_rerun_says_so_and_keeps_its_last_lines() {
        let mut g = OutputGate::default();
        let ok = many(40, None);
        let out = test_output(
            &as_refs(&ok),
            "1.00",
            "test result: ok. 40 passed; 0 failed",
        );
        g.admit(1, "bash", &bash("cargo test"), None, &out, false);
        let a = g.admit(
            2,
            "bash",
            &bash("cargo test"),
            None,
            &out.replace("1.00s", "1.37s"),
            false,
        );
        assert_eq!(a.rule, Some(Rule::RepeatRun));
        assert!(
            a.content
                .starts_with("[the same output as this command's run 1 request ago"),
            "{}",
            a.content
        );
        assert!(
            a.content
                .ends_with("test result: ok. 40 passed; 0 failed\n[exit 0]"),
            "{}",
            a.content
        );
        assert_eq!(a.content.lines().count(), 1 + KEEP_LAST);
        // Another command with the same large output gets a fingerprint reference.
        assert_eq!(
            g.admit(3, "bash", &bash("cargo test -p x"), None, &out, false)
                .rule,
            Some(Rule::RepeatOutput)
        );
        let full = json!({"command": "cargo test", "timeout_secs": null, "full_output": true});
        assert_eq!(g.admit(4, "bash", &full, None, &out, false).content, out);
    }

    #[test]
    fn identical_large_output_from_a_different_command_points_back_to_prior_call() {
        let mut g = OutputGate::default();
        let out = format!(
            "{}\n[exit 0]",
            (0..100)
                .map(|i| format!("record {} {}", letters(i), "x".repeat(30)))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let first = g.admit(4, "bash", &bash("cargo test | grep a"), None, &out, false);
        assert_eq!(first.rule, None);

        let same = g.admit(7, "bash", &bash("cargo test | grep b"), None, &out, false);
        assert_eq!(same.rule, Some(Rule::RepeatOutput), "{}", same.content);
        assert!(
            same.content.contains("cargo test | grep a"),
            "{}",
            same.content
        );
        assert!(same.content.contains("3 requests ago"), "{}", same.content);
        assert!(
            same.content.contains("first and last 3 lines"),
            "{}",
            same.content
        );
        assert!(
            same.content.contains("pass full_output"),
            "{}",
            same.content
        );
        assert!(
            same.content.contains("record aa") && same.content.contains("record dv"),
            "{}",
            same.content
        );
        assert_eq!(same.content.lines().count(), 1 + 6);
    }

    #[test]
    fn repeat_output_does_not_hide_failures_small_or_distinct_outputs() {
        let mut g = OutputGate::default();
        let out = format!(
            "{}\n[exit 0]",
            (0..100)
                .map(|i| format!("record {} {}", letters(i), "x".repeat(30)))
                .collect::<Vec<_>>()
                .join("\n")
        );
        g.admit(1, "bash", &bash("cmd a"), None, &out, false);

        let failed = out.clone();
        assert_eq!(
            g.admit(2, "bash", &bash("cmd b"), None, &failed, true).rule,
            None
        );
        assert_eq!(
            g.admit(3, "bash", &bash("cmd c"), None, "short", false)
                .rule,
            None
        );
        let distinct = out.replace("record ay", "changed ay");
        assert_eq!(
            g.admit(4, "bash", &bash("cmd d"), None, &distinct, false)
                .rule,
            None
        );

        let full = json!({"command": "cmd e", "timeout_secs": null, "full_output": true});
        assert_eq!(g.admit(5, "bash", &full, None, &out, false).content, out);
    }

    #[test]
    fn a_flooded_output_is_fingerprinted_by_its_cleaned_content() {
        let mut g = OutputGate::default();
        let out = format!(
            "{}\n{}\n[exit 0]",
            (0..400)
                .map(|i| format!("chunk {i} of 400 written"))
                .collect::<Vec<_>>()
                .join("\n"),
            (0..60)
                .map(|i| format!("record {} {}", letters(i), "x".repeat(30)))
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert_eq!(
            g.admit(1, "bash", &bash("make a"), None, &out, false).rule,
            Some(Rule::Flood)
        );
        let again = g.admit(2, "bash", &bash("make b"), None, &out, false);
        assert_eq!(again.rule, Some(Rule::RepeatOutput), "{}", again.content);
        assert!(again.content.contains("`make a`"), "{}", again.content);
    }

    #[test]
    fn exact_command_rerun_keeps_repeat_run_precedence() {
        let mut g = OutputGate::default();
        let out = format!(
            "{}\n[exit 0]",
            (0..100)
                .map(|i| format!("record {} {}", letters(i), "x".repeat(30)))
                .collect::<Vec<_>>()
                .join("\n")
        );
        g.admit(1, "bash", &bash("same command"), None, &out, false);
        let a = g.admit(2, "bash", &bash("same command"), None, &out, false);
        assert_eq!(a.rule, Some(Rule::RepeatRun), "{}", a.content);
    }

    #[test]
    fn floods_collapse_to_their_ends_and_small_outputs_pass() {
        let mut g = OutputGate::default();
        let mut out: String = (0..200)
            .map(|i| format!("downloaded chunk {i} of 200 ({} bytes)\n", i * 512))
            .collect();
        out.push_str("done\n[exit 0]");
        let a = g.admit(1, "bash", &bash("./fetch.sh"), None, &out, false);
        assert_eq!(a.rule, Some(Rule::Flood), "{}", a.content);
        assert!(a.content.starts_with("downloaded chunk 0 of 200 (0 bytes)\ndownloaded chunk 1 of 200 (512 bytes)\n[... 197 similar lines;"), "{}", a.content);
        assert!(
            a.content
                .ends_with("downloaded chunk 199 of 200 (101888 bytes)\ndone\n[exit 0]"),
            "{}",
            a.content
        );
        // Distinct lines are not a flood, and small outputs are not gated.
        let distinct = "a.rs\nb.rs\nc.rs\nd.rs\ne.rs\nf.rs\n[exit 0]";
        assert_eq!(
            g.admit(2, "bash", &bash("ls"), None, distinct, false).rule,
            None
        );
        let small = "x 1\nx 2\nx 3\nx 4\nx 5\nx 6\n[exit 0]";
        assert_eq!(
            g.admit(3, "bash", &bash("seq"), None, small, false).rule,
            None
        );
        // Other tools pass untouched.
        let w = g.admit(
            4,
            "write_file",
            &json!({"path": "a"}),
            Some("/w/a"),
            "wrote a (3 bytes)",
            false,
        );
        assert_eq!(w.rule, None);
    }

    #[test]
    fn run_noise_is_not_news_but_small_numbers_are() {
        assert_eq!(
            timeless("[dizzid 1795669051] listening on /T/.tmpCBybFP/h.sock in 0.40s"),
            timeless("[dizzid 1795669099] listening on /T/.tmpZ9x2Qa/h.sock in 1.20s")
        );
        assert_eq!(
            timeless("Running unittests (target/debug/deps/dizzi-af5b06ccca4eab06)"),
            timeless("Running unittests (target/debug/deps/dizzi-0123456789abcdef)")
        );
        assert_ne!(timeless("src/a.rs:120:5"), timeless("src/a.rs:140:5"));
        assert_ne!(
            timeless("22 passed; 0 failed"),
            timeless("21 passed; 1 failed")
        );
    }

    #[test]
    fn a_new_diagnostic_survives_when_the_rerun_fold_is_not_worth_it() {
        // A small rerun: folding saves under MIN_SAVING, so the gate falls
        // back to the flood pass. The new diagnostic is not near-identical
        // to its neighbours, so it is kept.
        let mut g = OutputGate::default();
        let mut before: String = (0..30).map(|i| format!("chunk {i} done\n")).collect();
        before.push_str("summary: ok\n[exit 0]");
        let after = before.replace(
            "chunk 29 done\n",
            "chunk 29 done\nwarning: disk almost full on /dev/disk3\n",
        );
        g.admit(1, "bash", &bash("./sync.sh"), None, &before, false);
        let a = g.admit(2, "bash", &bash("./sync.sh"), None, &after, false);
        assert!(
            a.content
                .contains("warning: disk almost full on /dev/disk3"),
            "{}",
            a.content
        );
        assert!(
            a.content.ends_with("summary: ok\n[exit 0]"),
            "{}",
            a.content
        );
    }

    #[test]
    fn terminal_control_is_stripped() {
        assert_eq!(
            strip_terminal("\x1b[32mok\x1b[0m\n10%\r50%\r100%\nend\r\n"),
            "ok\n100%\nend\n"
        );
    }
}
