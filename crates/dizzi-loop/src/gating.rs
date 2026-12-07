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
/// JSON output must be substantial before parsing and reshaping it is useful.
pub const JSON_FOLD_MIN_CHARS: usize = 4_000;
/// At least this many similarly shaped objects are needed before folding.
pub const JSON_FOLD_MIN_ENTRIES: usize = 4;

const FULL: &str = "pass full_output: true to see all of it";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    RepeatRead,
    RepeatRun,
    RepeatOutput,
    Flood,
    JsonFold,
}

/// The bash result class used for same-turn repetition nudges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommandResult {
    Exit(i32),
    TimedOut(u64),
    Interrupted,
    Success,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum FailureClass {
    Exit(i32),
    Timeout,
    Interrupted,
}

impl CommandResult {
    fn failure_class(self) -> Option<FailureClass> {
        match self {
            Self::Exit(code) if code != 0 => Some(FailureClass::Exit(code)),
            Self::TimedOut(_) => Some(FailureClass::Timeout),
            Self::Interrupted => Some(FailureClass::Interrupted),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandOutcome {
    pub is_error: bool,
    pub result: CommandResult,
}

impl Rule {
    pub fn as_str(self) -> &'static str {
        match self {
            Rule::RepeatRead => "repeat-read",
            Rule::RepeatRun => "repeat-run",
            Rule::RepeatOutput => "repeat-output",
            Rule::Flood => "flood",
            Rule::JsonFold => "json-fold",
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
    /// (normalized command shape, failure class) -> failures this human turn.
    failures: HashMap<(u64, FailureClass), usize>,
    pub stats: GateStats,
}

impl OutputGate {
    /// Start a human turn; command failure repetition does not cross this boundary.
    pub fn begin_turn(&mut self) {
        self.failures.clear();
    }

    /// Gates a result and adds a nudge when this command shape failed the same
    /// way earlier in the current turn.
    pub fn admit_command(
        &mut self,
        step: u32,
        name: &str,
        input: &Value,
        file: Option<&str>,
        content: &str,
        outcome: CommandOutcome,
    ) -> Admitted {
        let CommandOutcome { is_error, result } = outcome;
        let mut admitted = self.admit(step, name, input, file, content, is_error);
        if matches!(name, "write_file" | "edit_file") && !is_error {
            // A rerun after an edit is iteration, not repetition; a time
            // limit does not care about edits, so timeouts are kept.
            self.failures
                .retain(|(_, class), _| !matches!(class, FailureClass::Exit(_)));
        }
        if name != "bash" {
            return admitted;
        }
        let Some(class) = result.failure_class() else {
            return admitted;
        };
        let command = input["command"].as_str().unwrap_or_default();
        if class == FailureClass::Exit(1) && answers_by_exit_status(command) {
            return admitted;
        }
        let shape = command_shape(command);
        let key = (hash(&shape), class);
        let count = self.failures.entry(key).or_default();
        *count += 1;
        if *count < 2 {
            return admitted;
        }
        let note = match result {
            CommandResult::Exit(code) => format!("exit {code}"),
            CommandResult::TimedOut(secs) => format!("killed by the {secs}s limit"),
            CommandResult::Interrupted => "interrupted".to_string(),
            _ => unreachable!(),
        };
        let prefix = format!(
            "[this command shape already failed this turn: {} times, {}]\n",
            count, note
        );
        admitted.content.insert_str(0, &prefix);
        self.stats.admitted += prefix.chars().count() as u64;
        admitted
    }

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
        let stripped = strip_terminal(content);
        // A document the JSON fold reshapes skips the flood scan: the two
        // together cost more than the gate's budget on a 400KB output, and
        // a parsed JSON document has no floods worth folding.
        let folded = if is_error || full {
            None
        } else {
            fold_json_output(&stripped)
        };
        let cleaned = match folded {
            Some(_) => stripped,
            None => collapse_floods(&stripped),
        };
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
        if let Some(f) = folded {
            let a = worth(content, f, Rule::JsonFold);
            if a.rule.is_some() {
                return a;
            }
        }
        if cleaned != content {
            let a = worth(content, cleaned, Rule::Flood);
            if a.rule.is_some() {
                return a;
            }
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

fn is_large_json_candidate(content: &str) -> bool {
    content.len() >= JSON_FOLD_MIN_CHARS
        && matches!(
            content.trim_start().as_bytes().first(),
            Some(b'{') | Some(b'[')
        )
}

/// Fold large JSON documents and JSON-lines without hiding their first record
/// or the shape of repeated array entries. JSONL keeps its first row and count.
fn fold_json_output(content: &str) -> Option<String> {
    if !is_large_json_candidate(content) {
        return None;
    }

    let (body, trailer) = split_exit_trailer(content);
    if trailer.as_deref().is_some_and(|t| t != "[exit 0]") {
        return None;
    }
    let body_trimmed = body.trim();
    if let Ok(mut value) = serde_json::from_str::<Value>(body_trimmed) {
        let mut folded_count = 0;
        fold_object_arrays(&mut value, &mut folded_count);
        if folded_count == 0 {
            return None;
        }
        let pretty = serde_json::to_string_pretty(&value).ok()?;
        let mut result = format!(
            "[JSON folded: {folded_count} array entries not shown; each has the same keys as the entry kept before it, but its values may differ; project with jq or pass full_output: true]\n{pretty}"
        );
        if let Some(t) = trailer {
            result.push('\n');
            result.push_str(&t);
        }
        return Some(result);
    }

    let non_empty: Vec<&str> = body
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    if non_empty.len() < JSON_FOLD_MIN_ENTRIES {
        return None;
    }
    // Do not treat a pretty-printed document as JSONL: every non-empty line
    // must parse on its own as an object with the first row's keys.
    let mut keys: Option<Vec<String>> = None;
    for line in &non_empty {
        let Value::Object(row) = serde_json::from_str::<Value>(line).ok()? else {
            return None;
        };
        let mut row_keys: Vec<String> = row.keys().cloned().collect();
        row_keys.sort();
        match &keys {
            None => keys = Some(row_keys),
            Some(k) if *k == row_keys => {}
            Some(_) => return None,
        }
    }
    let mut result = format!(
        "[JSON folded: {} JSON lines with the same keys; showing the first, the other values not shown; project with jq or pass full_output: true]\n{}\n[... {} more lines with the same keys]",
        non_empty.len(),
        non_empty[0],
        non_empty.len() - 1
    );
    if let Some(t) = trailer {
        result.push('\n');
        result.push_str(&t);
    }
    Some(result)
}

fn split_exit_trailer(content: &str) -> (&str, Option<String>) {
    let trimmed = content.trim_end_matches(['\n', '\r']);
    let Some((body, last)) = trimmed.rsplit_once('\n') else {
        return (content, None);
    };
    if last.starts_with("[exit ") && last.ends_with(']') {
        let code = &last[6..last.len() - 1];
        if !code.is_empty() && code.bytes().all(|b| b.is_ascii_digit()) {
            return (body, Some(last.to_string()));
        }
    }
    (content, None)
}

fn fold_object_arrays(value: &mut Value, folded_count: &mut usize) {
    match value {
        Value::Array(items) => {
            for item in items.iter_mut() {
                fold_object_arrays(item, folded_count);
            }
            if items.len() < JSON_FOLD_MIN_ENTRIES {
                return;
            }
            let Some(Value::Object(first)) = items.first() else {
                return;
            };
            let keys: Vec<&str> = first.keys().map(String::as_str).collect();
            if items.iter().all(|item| {
                item.as_object().is_some_and(|object| {
                    object.len() == keys.len() && keys.iter().all(|key| object.contains_key(*key))
                })
            }) {
                let removed = items.len() - 1;
                *folded_count += removed;
                let marker =
                    format!("[... {removed} more entries with the same keys, values not shown]");
                items.truncate(1);
                items.push(Value::String(marker));
            }
        }
        Value::Object(object) => {
            for item in object.values_mut() {
                fold_object_arrays(item, folded_count);
            }
        }
        _ => {}
    }
}

/// Programs whose exit 1 is an answer (no match, files differ, false), not
/// a failure: repeating them with new arguments is exploration.
fn answers_by_exit_status(command: &str) -> bool {
    command
        .split(['|', ';', '&'])
        .filter_map(|segment| segment.split_whitespace().next())
        .map(|p| p.rsplit('/').next().unwrap_or(p))
        .any(|p| {
            matches!(
                p,
                "grep"
                    | "egrep"
                    | "fgrep"
                    | "rg"
                    | "ag"
                    | "ack"
                    | "diff"
                    | "cmp"
                    | "test"
                    | "["
                    | "pgrep"
            )
        })
}

/// Keep command identity and subcommands while normalizing values such as
/// paths, numbers, and quoted strings. Shell operators retain command order.
fn command_shape(command: &str) -> String {
    let mut segments = Vec::<(String, Vec<String>)>::new();
    let mut segment = Vec::new();
    let mut token = String::new();
    let mut quote = None;
    let mut operator = String::new();
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
                segment.push("<quoted>".into());
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                if !token.is_empty() {
                    segment.push(std::mem::take(&mut token));
                }
                quote = Some(ch);
            }
            '&' if chars.peek() == Some(&'&') => {
                chars.next();
                if !token.is_empty() {
                    segment.push(std::mem::take(&mut token));
                }
                if !segment.is_empty() {
                    segments.push((std::mem::take(&mut operator), std::mem::take(&mut segment)));
                }
                operator = "&&".into();
            }
            '|' | ';' => {
                let op = if ch == '|' && chars.peek() == Some(&'|') {
                    chars.next();
                    "||"
                } else if ch == '|' {
                    "|"
                } else {
                    ";"
                };
                if !token.is_empty() {
                    segment.push(std::mem::take(&mut token));
                }
                if !segment.is_empty() {
                    segments.push((std::mem::take(&mut operator), std::mem::take(&mut segment)));
                }
                operator = op.into();
            }
            c if c.is_whitespace() => {
                if !token.is_empty() {
                    segment.push(std::mem::take(&mut token));
                }
            }
            _ => token.push(ch),
        }
    }
    if !token.is_empty() {
        segment.push(token);
    }
    if !segment.is_empty() {
        segments.push((operator, segment));
    }

    segments
        .into_iter()
        .map(|(operator, tokens)| {
            let Some(program) = tokens.first() else {
                return String::new();
            };
            let program = std::path::Path::new(program)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(program);
            let mut out = vec![program.to_string()];
            let subcommand = matches!(
                program,
                "cargo" | "git" | "npm" | "npx" | "pnpm" | "yarn" | "docker" | "kubectl" | "dizzi"
            );
            let mut kept_subcommand = false;
            for arg in tokens.iter().skip(1) {
                if subcommand && !kept_subcommand && !arg.starts_with('-') && !arg.starts_with('<')
                {
                    out.push(arg.clone());
                    kept_subcommand = true;
                } else if arg.starts_with('-') {
                    out.push(match arg.split_once('=') {
                        Some((flag, _)) => format!("{flag}=<arg>"),
                        None => arg.clone(),
                    });
                } else {
                    out.push("<arg>".into());
                }
            }
            format!("{operator} {}", out.join(" ")).trim().to_string()
        })
        .collect::<Vec<_>>()
        .join(" && ")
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

    fn command_outcome(is_error: bool, result: CommandResult) -> CommandOutcome {
        CommandOutcome { is_error, result }
    }

    #[test]
    fn an_edit_between_failing_runs_is_iteration_but_a_timeout_still_counts() {
        let mut g = OutputGate::default();
        let fail = |g: &mut OutputGate, step, cmd: &str, r| {
            g.admit_command(
                step,
                "bash",
                &bash(cmd),
                None,
                "x",
                command_outcome(true, r),
            )
            .content
        };
        fail(&mut g, 1, "cargo test -p a", CommandResult::Exit(101));
        fail(
            &mut g,
            2,
            "sleep 590 && ./sweep.sh",
            CommandResult::TimedOut(600),
        );
        let edit = json!({"path": "src/lib.rs", "old_string": "a", "new_string": "b"});
        g.admit_command(
            3,
            "edit_file",
            &edit,
            None,
            "edited",
            command_outcome(false, CommandResult::Other),
        );
        assert_eq!(
            fail(&mut g, 4, "cargo test -p a", CommandResult::Exit(101)),
            "x"
        );
        assert!(fail(
            &mut g,
            5,
            "sleep 591 && ./sweep.sh",
            CommandResult::TimedOut(600)
        )
        .starts_with("[this command shape already failed this turn: 2 times"));
    }

    #[test]
    fn a_search_that_finds_nothing_is_not_a_failure() {
        let mut g = OutputGate::default();
        for (step, cmd) in [
            (1, "rg foo src"),
            (2, "rg bar src"),
            (3, "grep -rn baz . | head"),
        ] {
            let a = g.admit_command(
                step,
                "bash",
                &bash(cmd),
                None,
                "[exit 1]",
                command_outcome(true, CommandResult::Exit(1)),
            );
            assert_eq!(a.content, "[exit 1]", "{cmd}");
        }
        // A real error from the same tool still counts.
        g.admit_command(
            4,
            "bash",
            &bash("rg [ src"),
            None,
            "e",
            command_outcome(true, CommandResult::Exit(2)),
        );
        let a = g.admit_command(
            5,
            "bash",
            &bash("rg ( src"),
            None,
            "e",
            command_outcome(true, CommandResult::Exit(2)),
        );
        assert!(
            a.content.starts_with("[this command shape already failed"),
            "{}",
            a.content
        );
    }

    #[test]
    fn repeated_failed_command_shapes_nudge_even_when_full_output_is_requested() {
        let mut g = OutputGate::default();
        let first = g.admit_command(
            1,
            "bash",
            &bash("sleep 590 && cargo bench target-a"),
            None,
            "partial output",
            command_outcome(true, CommandResult::TimedOut(600)),
        );
        assert_eq!(first.content, "partial output");
        let mut full = bash("sleep 591 && cargo bench target-b");
        full["full_output"] = json!(true);
        let second = g.admit_command(
            2,
            "bash",
            &full,
            None,
            "partial output",
            command_outcome(true, CommandResult::TimedOut(600)),
        );
        assert!(second.content.starts_with(
            "[this command shape already failed this turn: 2 times, killed by the 600s limit]\n"
        ));
        assert!(second.content.ends_with("partial output"));

        let distinct = g.admit_command(
            3,
            "bash",
            &bash("cargo build target-b"),
            None,
            "another failure",
            command_outcome(true, CommandResult::TimedOut(600)),
        );
        assert_eq!(distinct.content, "another failure");
    }

    #[test]
    fn command_shape_buckets_values_but_preserves_program_and_subcommand() {
        assert_eq!(
            command_shape("sleep 590 && cargo bench target-a"),
            command_shape("sleep 591 && cargo bench target-b")
        );
        assert_eq!(
            command_shape("cargo bench --timeout=590 target-a"),
            command_shape("cargo bench --timeout=591 target-b")
        );
        assert_ne!(command_shape("cargo test"), command_shape("cargo build"));
        assert_ne!(
            command_shape("cargo test -p dizzi"),
            command_shape("cargo build -p dizzi")
        );
        assert_ne!(
            command_shape("cargo test"),
            command_shape("cargo test --release")
        );
        assert_eq!(
            command_shape("cargo test /tmp/work/file.rs"),
            command_shape("cargo test /tmp/other/file.rs")
        );
        assert_ne!(
            command_shape("cargo test && grep fail log.txt"),
            command_shape("cargo test || grep fail log.txt")
        );
    }

    #[test]
    fn only_the_same_failure_class_repeats_within_a_turn() {
        let mut g = OutputGate::default();
        g.admit_command(
            1,
            "bash",
            &bash("cargo test"),
            None,
            "failed",
            command_outcome(true, CommandResult::Exit(101)),
        );
        let timeout = g.admit_command(
            2,
            "bash",
            &bash("cargo test"),
            None,
            "failed",
            command_outcome(true, CommandResult::TimedOut(600)),
        );
        assert_eq!(timeout.content, "failed");
        let same_exit = g.admit_command(
            3,
            "bash",
            &bash("cargo test"),
            None,
            "again",
            command_outcome(true, CommandResult::Exit(101)),
        );
        assert!(same_exit
            .content
            .starts_with("[this command shape already failed this turn: 2 times, exit 101]\n"));

        g.begin_turn();
        let next_turn = g.admit_command(
            4,
            "bash",
            &bash("cargo test"),
            None,
            "again",
            command_outcome(true, CommandResult::Exit(101)),
        );
        assert_eq!(next_turn.content, "again");
        let success = g.admit_command(
            5,
            "bash",
            &bash("cargo test"),
            None,
            "ok",
            command_outcome(false, CommandResult::Success),
        );
        assert_eq!(success.content, "ok");

        let mut timeouts = OutputGate::default();
        for timeout in [300, 600] {
            let result = timeouts.admit_command(
                timeout as u32,
                "bash",
                &bash("cargo bench target-a"),
                None,
                "timed out",
                command_outcome(true, CommandResult::TimedOut(timeout)),
            );
            if timeout == 600 {
                assert!(result.content.starts_with(
                    "[this command shape already failed this turn: 2 times, killed by the 600s limit]\n"
                ));
            }
        }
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

    #[test]
    fn large_json_folds_repeated_object_shapes_and_keeps_scalars() {
        let input_json = json!({
            "model_name": "test-model",
            "trials": (0..80).map(|i| json!({
                "trial_id": i,
                "result": {"status": "passed", "score": 0.95},
                "agent_result": "x".repeat(80),
            })).collect::<Vec<_>>(),
        });
        let raw = serde_json::to_string_pretty(&input_json).unwrap();
        assert!(raw.len() > JSON_FOLD_MIN_CHARS);
        let mut gate = OutputGate::default();
        let admitted = gate.admit(1, "bash", &bash("cat lock.json"), None, &raw, false);
        assert_eq!(admitted.rule, Some(Rule::JsonFold), "{}", admitted.content);
        let json_start = admitted.content.find('\n').unwrap() + 1;
        let folded: Value = serde_json::from_str(&admitted.content[json_start..]).unwrap();
        assert_eq!(folded["model_name"], "test-model");
        assert_eq!(folded["trials"][0]["trial_id"], 0);
        assert_eq!(folded["trials"].as_array().unwrap().len(), 2);
        assert!(folded["trials"][1]
            .as_str()
            .unwrap()
            .contains("79 more entries with the same keys, values not shown"));
        assert!(admitted.content.contains("values may differ"));
        assert!(admitted.content.len() < raw.len());
        // read_file shows numbered lines, which are not JSON: it passes.
        let input = json!({"path": "lock.json", "full_output": null});
        let numbered: String = raw
            .lines()
            .enumerate()
            .map(|(i, l)| format!("{:>6}\t{l}\n", i + 1))
            .collect();
        assert_eq!(
            gate.admit(
                2,
                "read_file",
                &input,
                Some("/tmp/lock.json"),
                &numbered,
                false
            )
            .rule,
            None
        );
        let mut bash_gate = OutputGate::default();
        let with_exit = format!("{raw}\n[exit 0]");
        let bash_admitted =
            bash_gate.admit(1, "bash", &bash("cat lock.json"), None, &with_exit, false);
        assert_eq!(bash_admitted.rule, Some(Rule::JsonFold));
        assert!(bash_admitted.content.ends_with("[exit 0]"));
    }

    #[test]
    fn large_json_lines_keep_first_record_and_count_the_rest() {
        let raw = (0..100)
            .map(|i| serde_json::to_string(&json!({"id": i, "payload": "x".repeat(80)})).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        let mut gate = OutputGate::default();
        let admitted = gate.admit(1, "bash", &bash("cat results.jsonl"), None, &raw, false);
        assert_eq!(admitted.rule, Some(Rule::JsonFold), "{}", admitted.content);
        assert!(admitted
            .content
            .contains("100 JSON lines with the same keys; showing the first"));
        assert!(admitted.content.contains("\"id\":0"));
        assert!(admitted.content.len() < raw.len());
    }

    #[test]
    fn a_large_bracketed_log_is_not_json_and_still_collapses_its_floods() {
        let log = (0..400)
            .map(|i| format!("[12:00:{:02}] chunk {i} of 400 written", i % 60))
            .collect::<Vec<_>>()
            .join("\n");
        let mut gate = OutputGate::default();
        let a = gate.admit(1, "bash", &bash("./sweep.sh"), None, &log, false);
        assert_eq!(a.rule, Some(Rule::Flood), "{}", a.content);
    }

    #[test]
    fn json_lines_with_different_keys_do_not_fold() {
        let raw = (0..100)
            .map(|i| {
                let row = if i == 57 {
                    json!({"id": i, "error": "x".repeat(80)})
                } else {
                    json!({"id": i, "payload": "x".repeat(80)})
                };
                serde_json::to_string(&row).unwrap()
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut gate = OutputGate::default();
        let a = gate.admit(1, "bash", &bash("cat results.jsonl"), None, &raw, false);
        assert_ne!(a.rule, Some(Rule::JsonFold), "{}", a.content);
        assert!(a.content.contains("\"id\":57"), "{}", a.content);
    }

    #[test]
    fn json_fold_skips_small_failed_distinct_and_full_outputs() {
        let raw = serde_json::to_string(&json!({"items": (0..80).map(|i| json!({"id": i, "value": "x".repeat(80)})).collect::<Vec<_>>()})).unwrap();
        let mut gate = OutputGate::default();
        let full = json!({"command": "cat results.json", "full_output": true});
        assert_eq!(gate.admit(1, "bash", &full, None, &raw, false).rule, None);
        assert_eq!(
            gate.admit(2, "bash", &bash("cat results.json"), None, &raw, true)
                .rule,
            None
        );
        let distinct = serde_json::to_string(&json!({"items": (0..80).map(|i| {
            if i % 2 == 0 { json!({"id": i, "value": "x".repeat(80)}) }
            else { json!({"id": i, "value": "x".repeat(80), "extra": true}) }
        }).collect::<Vec<_>>()}))
        .unwrap();
        assert_eq!(
            gate.admit(
                3,
                "bash",
                &bash("cat distinct.json"),
                None,
                &distinct,
                false
            )
            .rule,
            None
        );
        assert_eq!(
            gate.admit(4, "bash", &bash("echo"), None, "{\"a\":1}", false)
                .rule,
            None
        );
        assert_eq!(
            gate.admit(
                5,
                "bash",
                &bash("cat failed.json"),
                None,
                &format!("{raw}\n[exit 1]"),
                false
            )
            .rule,
            None
        );
    }
}
