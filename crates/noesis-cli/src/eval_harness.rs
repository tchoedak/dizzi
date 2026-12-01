//! `noesis eval harness`: the human's own `noesis run` and Claude Code
//! sessions side by side, per workspace (agent-loop.md "How it is judged").
//! Two of the three numbers that decide the tracer bullet come from the
//! transcripts: corrections (the wording heuristic, memory.md section 6)
//! and cost at list price. Whether each task got done is still the human's
//! call. Interrupts are shown too: Ctrl-C is the human steering.
//!
//! Only interactive Claude Code sessions count (entrypoint `cli`): `-p`
//! runs, and the sessions noesisd starts for sleep and review, are not the
//! human working.
//!
//! Claude Code's cost is its own `cost-state` record where it wrote one:
//! it makes requests the transcript never shows (titles, suggestions, side
//! models), about 5% of one session checked. Its total only grows within a
//! process, so each process's largest is summed. `noesis run` sends no
//! request its transcript does not record.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write;

use noesis_episodes::prompts::prompts;
use noesis_loop::agent::INTERRUPTED;
use noesis_loop::api::Usage;
use noesis_memory::report::{is_correction, rate_difference};
use serde_json::Value;

use crate::eval_memory::{plural, share, signed};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Harness {
    Noesis,
    ClaudeCode,
}

impl Harness {
    fn name(self) -> &'static str {
        match self {
            Harness::Noesis => "noesis run",
            Harness::ClaudeCode => "Claude Code",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    pub harness: Harness,
    pub cwd: String,
    /// Unix seconds of the first prompt.
    pub started: i64,
    pub prompts: Vec<String>,
    pub interrupts: u64,
    /// List price of the responses whose model has a known price.
    pub dollars: f64,
    /// Responses from a model without a listed price.
    pub unpriced: u64,
}

/// One transcript, if it is a session to count: a `noesis run` session, or
/// an interactive Claude Code one with at least one prompt.
pub fn session(text: &str) -> Option<Session> {
    let mut harness = None;
    let mut cwd = None;
    let mut interrupts = 0;
    // Claude Code writes a response once per content block, each line with
    // the same id and usage; the last one counts.
    let mut responses: HashMap<String, (String, Usage)> = HashMap::new();
    let mut anonymous = Vec::new();
    // Claude Code's own running total, per process.
    let mut recorded: HashMap<String, f64> = HashMap::new();
    for line in text.lines() {
        let Ok(e) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if e["subtype"] == "noesis_session" {
            harness = Some(Harness::Noesis);
            cwd = e["cwd"].as_str().map(str::to_string);
            continue;
        }
        if harness.is_none() {
            match e["entrypoint"].as_str() {
                Some("cli") => harness = Some(Harness::ClaudeCode),
                Some(_) => return None,
                None => {}
            }
        }
        if cwd.is_none() {
            cwd = e["cwd"].as_str().map(str::to_string);
        }
        match e["type"].as_str() {
            Some("assistant") => {
                let m = &e["message"];
                let r = (
                    m["model"].as_str().unwrap_or_default().to_string(),
                    Usage::of(m),
                );
                match m["id"].as_str() {
                    Some(id) => {
                        responses.insert(id.to_string(), r);
                    }
                    None => anonymous.push(r),
                }
            }
            Some("user") if interrupted(&e) => interrupts += 1,
            Some("cost-state") => {
                if let Some(c) = e["totalCostUSD"].as_f64() {
                    let top = recorded.entry(e["startTime"].to_string()).or_insert(c);
                    *top = top.max(c);
                }
            }
            _ => {}
        }
    }
    let harness = harness?;
    let ps = prompts(text);
    let started = ps.first()?.at;
    let (mut dollars, mut unpriced) = (0.0, 0);
    if recorded.is_empty() {
        for (model, u) in responses.into_values().chain(anonymous) {
            match u.dollars(&model) {
                Some(d) => dollars += d,
                None => unpriced += 1,
            }
        }
    } else {
        dollars = recorded.values().sum();
    }
    Some(Session {
        harness,
        cwd: cwd.unwrap_or_default(),
        started,
        prompts: ps.into_iter().map(|p| p.text).collect(),
        interrupts,
        dollars,
        unpriced,
    })
}

/// The human stopped a turn: noesis's note, or Claude Code's marker.
fn interrupted(e: &Value) -> bool {
    let c = &e["message"]["content"];
    let texts: Vec<&str> = match c.as_str() {
        Some(s) => vec![s],
        None => c
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| b["text"].as_str())
            .collect(),
    };
    texts
        .iter()
        .any(|t| *t == INTERRUPTED || t.starts_with("[Request interrupted by user"))
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Tally {
    pub sessions: u64,
    pub prompts: u64,
    /// Prompts after a session's first: the ones that can correct.
    pub follow_ups: u64,
    pub corrections: u64,
    pub interrupts: u64,
    pub dollars: f64,
    pub unpriced: u64,
}

impl Tally {
    fn add(&mut self, s: &Session) {
        self.sessions += 1;
        self.prompts += s.prompts.len() as u64;
        self.follow_ups += s.prompts.len().saturating_sub(1) as u64;
        self.corrections += s
            .prompts
            .iter()
            .skip(1)
            .filter(|p| is_correction(p))
            .count() as u64;
        self.interrupts += s.interrupts;
        self.dollars += s.dollars;
        self.unpriced += s.unpriced;
    }
}

/// Per workspace, per harness.
pub type Table = BTreeMap<String, BTreeMap<Harness, Tally>>;

pub fn tally(sessions: &[Session], since: i64) -> Table {
    let mut t = Table::new();
    for s in sessions.iter().filter(|s| s.started >= since) {
        t.entry(s.cwd.clone())
            .or_default()
            .entry(s.harness)
            .or_default()
            .add(s);
    }
    t
}

fn money(d: f64) -> String {
    format!("${d:.2}")
}

fn per(d: f64, n: u64) -> String {
    if n == 0 {
        "-".into()
    } else {
        money(d / n as f64)
    }
}

pub fn render(t: &Table, days: u32) -> String {
    let mut o = String::new();
    let both: Vec<(&String, &BTreeMap<Harness, Tally>)> =
        t.iter().filter(|(_, h)| h.len() == 2).collect();
    let only = |h: Harness| {
        t.values()
            .filter(|x| x.len() == 1 && x.contains_key(&h))
            .map(|x| x[&h].sessions)
            .sum::<u64>()
    };
    let _ = writeln!(
        o,
        "last {}: {} where both harnesses ran; elsewhere {} of noesis run, {} of Claude Code",
        plural(u64::from(days), "day"),
        plural(both.len() as u64, "workspace"),
        plural(only(Harness::Noesis), "session"),
        plural(only(Harness::ClaudeCode), "session"),
    );
    if both.is_empty() {
        let _ = writeln!(
            o,
            "\nNothing to compare yet: run noesis run and Claude Code on tasks in the same repository."
        );
        return o;
    }
    let mut pooled: BTreeMap<Harness, Tally> = BTreeMap::new();
    for (cwd, hs) in &both {
        let _ = writeln!(o, "\n{cwd}");
        let _ = writeln!(
            o,
            "  {:<13}{:>9}{:>9}{:>14}{:>12}{:>12}{:>13}",
            "", "sessions", "prompts", "corrected", "interrupts", "cost", "per prompt"
        );
        for (h, x) in hs.iter() {
            let p = pooled.entry(*h).or_default();
            p.sessions += x.sessions;
            p.prompts += x.prompts;
            p.follow_ups += x.follow_ups;
            p.corrections += x.corrections;
            p.interrupts += x.interrupts;
            p.dollars += x.dollars;
            p.unpriced += x.unpriced;
            let _ = writeln!(
                o,
                "  {:<13}{:>9}{:>9}{:>14}{:>12}{:>12}{:>13}",
                h.name(),
                x.sessions,
                x.prompts,
                share(x.corrections, x.follow_ups),
                x.interrupts,
                money(x.dollars),
                per(x.dollars, x.prompts)
            );
        }
    }
    let (n, c) = (&pooled[&Harness::Noesis], &pooled[&Harness::ClaudeCode]);
    let _ = writeln!(o, "\nall shared workspaces, noesis run - Claude Code:");
    let diff = match rate_difference((n.corrections, n.follow_ups), (c.corrections, c.follow_ups)) {
        Some((d, lo, hi)) => format!("{} ({} to {}, 95%)", signed(d), signed(lo), signed(hi)),
        None => "too few follow-up prompts to compare".into(),
    };
    let _ = writeln!(o, "  follow-up prompts that correct: {diff}");
    let _ = writeln!(
        o,
        "  cost per prompt: {} vs {}",
        per(n.dollars, n.prompts),
        per(c.dollars, c.prompts)
    );
    let unpriced = n.unpriced + c.unpriced;
    if unpriced > 0 {
        let _ = writeln!(
            o,
            "  {} from models without a listed price are not in the costs",
            plural(unpriced, "response")
        );
    }
    let _ = writeln!(
        o,
        "\nCorrections are a wording heuristic on the next prompt. Costs are at list price: Claude Code's own record of everything it sent, and for noesis run its transcript's usage (web searches not included). Whether each task got done is not in the transcripts."
    );
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn lines(entries: &[Value]) -> String {
        entries
            .iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn usage(output: u64) -> Value {
        json!({"input_tokens": 0, "output_tokens": output, "cache_read_input_tokens": 0,
            "cache_creation_input_tokens": 0})
    }

    #[test]
    fn a_noesis_session_counts_prompts_interrupts_and_cost() {
        let t = lines(&[
            json!({"type": "system", "subtype": "noesis_session", "cwd": "/r",
                "timestamp": "2026-11-30T10:00:00Z"}),
            json!({"type": "user", "message": {"role": "user", "content": "fix it"},
                "timestamp": "2026-11-30T10:00:01Z"}),
            json!({"type": "assistant", "message": {"id": "m1", "model": "claude-opus-5-5",
                "usage": usage(1_000_000)}, "timestamp": "2026-11-30T10:00:02Z"}),
            json!({"type": "user", "isMeta": true, "message": {"role": "user",
                "content": [{"type": "text", "text": INTERRUPTED}]},
                "timestamp": "2026-11-30T10:00:03Z"}),
            json!({"type": "user", "message": {"role": "user", "content": "no, the other file"},
                "timestamp": "2026-11-30T10:00:04Z"}),
        ]);
        let s = session(&t).unwrap();
        assert_eq!(s.harness, Harness::Noesis);
        assert_eq!(s.cwd, "/r");
        assert_eq!(s.prompts, ["fix it", "no, the other file"]);
        assert_eq!(s.interrupts, 1);
        assert!((s.dollars - 20.0).abs() < 1e-9, "{}", s.dollars);
        let t = tally(&[s], 0);
        let x = &t["/r"][&Harness::Noesis];
        assert_eq!((x.follow_ups, x.corrections), (1, 1));
    }

    #[test]
    fn claude_code_counts_each_response_once_and_skips_non_interactive_runs() {
        let base = |entry: &str| {
            lines(&[
                json!({"type": "user", "entrypoint": entry, "cwd": "/r",
                    "message": {"role": "user", "content": "go"},
                    "timestamp": "2026-11-30T10:00:00Z"}),
                // One response written as two lines, one per content block.
                json!({"type": "assistant", "entrypoint": entry, "message": {"id": "m1",
                    "model": "claude-opus-5-5", "usage": usage(1_000_000)}}),
                json!({"type": "assistant", "entrypoint": entry, "message": {"id": "m1",
                    "model": "claude-opus-5-5", "usage": usage(1_000_000)}}),
                json!({"type": "user", "entrypoint": entry, "message": {"role": "user",
                    "content": [{"type": "text", "text": "[Request interrupted by user]"}]},
                    "timestamp": "2026-11-30T10:00:05Z"}),
                json!({"type": "assistant", "entrypoint": entry, "message": {"id": "m2",
                    "model": "claude-unknown", "usage": usage(5)}}),
            ])
        };
        let s = session(&base("cli")).unwrap();
        assert_eq!(s.harness, Harness::ClaudeCode);
        assert_eq!((s.prompts.len(), s.interrupts, s.unpriced), (1, 1, 1));
        assert!((s.dollars - 20.0).abs() < 1e-9, "{}", s.dollars);
        assert_eq!(session(&base("sdk-cli")), None);
        // Claude Code's own record wins: per process, its largest total.
        let with_state = base("cli")
            + "\n"
            + &lines(&[
                json!({"type": "cost-state", "startTime": 1, "totalCostUSD": 21.0}),
                json!({"type": "cost-state", "startTime": 1, "totalCostUSD": 22.5}),
                json!({"type": "cost-state", "startTime": 2, "totalCostUSD": 1.5}),
            ]);
        let s = session(&with_state).unwrap();
        assert_eq!((s.dollars, s.unpriced), (24.0, 0));
    }

    #[test]
    fn an_hour_long_cache_write_costs_twice_the_input_price() {
        let u = Usage::of(&json!({"usage": {"cache_creation_input_tokens": 1_000_000,
            "cache_creation": {"ephemeral_1h_input_tokens": 400_000}}}));
        // Opus 5.5 at $4 input: 600k at 1.25x and 400k at 2x.
        assert!((u.dollars("claude-opus-5-5").unwrap() - 6.2).abs() < 1e-9);
    }

    #[test]
    fn the_report_compares_only_workspaces_where_both_ran() {
        let s = |h, cwd: &str, prompts: &[&str], dollars| Session {
            harness: h,
            cwd: cwd.into(),
            started: 100,
            prompts: prompts.iter().map(|p| p.to_string()).collect(),
            interrupts: 0,
            dollars,
            unpriced: 0,
        };
        let t = tally(
            &[
                s(Harness::Noesis, "/a", &["go", "no, wrong"], 1.0),
                s(Harness::ClaudeCode, "/a", &["go", "thanks"], 3.0),
                s(Harness::ClaudeCode, "/b", &["go"], 1.0),
                s(Harness::Noesis, "/a", &["old"], 9.0),
            ],
            0,
        );
        let r = render(&t, 7);
        assert!(r.starts_with("last 7 days: 1 workspace where both harnesses ran; elsewhere 0 sessions of noesis run, 1 session of Claude Code"), "{r}");
        assert!(r.contains("cost per prompt: $3.33 vs $1.50"), "{r}");
        assert!(r.contains("too few follow-up prompts"), "{r}");
        let early = tally(&[s(Harness::Noesis, "/a", &["go"], 1.0)], 101);
        assert!(render(&early, 7).contains("Nothing to compare yet"));
    }
}
