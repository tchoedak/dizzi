//! Intentions (build item 6, intentions.md, inspiration 5.1-5.2): actions
//! to take later, bound to a cue the harness evaluates. Pure rules: the
//! lines the agent writes, cues, which intentions are due, the block shown,
//! the report. No IO.

pub mod judge;
pub mod report;

use std::fmt::Write;
use std::sync::OnceLock;

use noesis_contracts::Intention;
use noesis_memory::place::Place;
use regex::Regex;

/// Longest intention text, as for memories.
pub const MAX_TEXT_CHARS: usize = 280;

pub const CUE_NEXT: &str = "next-session";
pub const CUE_DATE: &str = "date";
pub const CUE_PLACE: &str = "place";

/// Asked of the agent at session start, like `predict:`.
pub const INSTRUCTION: &str = "noesis: when you leave work for later, write one line \
`later: <action>` and noesis will remind the next session in this repo. For a date, write \
`later on YYYY-MM-DD: <action>`; to be reminded when a file is touched, `later at \
path:<glob>: <action>`. When you finish or abandon a reminder noesis showed you, write \
`done: <id>` or `drop: <id> <why>` on its own line.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cue {
    NextSession,
    /// `YYYY-MM-DD`, UTC.
    Date(String),
    Place(Place),
}

impl Cue {
    /// The stored kind and value.
    pub fn stored(&self) -> (&'static str, Option<String>) {
        match self {
            Cue::NextSession => (CUE_NEXT, None),
            Cue::Date(d) => (CUE_DATE, Some(d.clone())),
            Cue::Place(p) => (CUE_PLACE, Some(p.render())),
        }
    }

    pub fn from_stored(kind: &str, value: Option<&str>) -> Result<Cue, String> {
        match (kind, value) {
            (CUE_NEXT, _) => Ok(Cue::NextSession),
            (CUE_DATE, Some(d)) => parse_date(d).map(|()| Cue::Date(d.to_string())),
            (CUE_PLACE, Some(p)) => Place::parse(p).map(Cue::Place),
            _ => Err(format!("bad cue {kind} {value:?}")),
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Cue::NextSession => "next session".into(),
            Cue::Date(d) => format!("on {d}"),
            Cue::Place(p) => format!("at {}", p.render()),
        }
    }
}

/// A line the agent wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line {
    Later {
        cue: Cue,
        text: String,
    },
    Done {
        id: String,
    },
    Drop {
        id: String,
        why: Option<String>,
    },
    /// A `later:` line that could not be used, and why.
    Bad {
        line: String,
        why: String,
    },
}

fn later_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^later(?:\s+on\s+(\S+)|\s+at\s+((?:path|cmd):.+?))?\s*:\s+(\S.*)$")
            .expect("later regex")
    })
}

fn close_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(done|drop):\s*(i-[0-9a-f]{6})\b\s*(.*)$").expect("close regex")
    })
}

/// The lines in a message, outside code fences. A line may start with a
/// list marker or be wrapped in backticks.
pub fn parse_lines(message: &str) -> Vec<Line> {
    let mut out = Vec::new();
    let mut fenced = false;
    for raw in message.lines() {
        let t = raw.trim();
        if t.starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        let t = t.trim_start_matches(['-', '*', '>', ' ']).trim();
        let t = t
            .strip_prefix('`')
            .and_then(|x| x.strip_suffix('`'))
            .unwrap_or(t);
        if let Some(c) = close_re().captures(t) {
            let id = c[2].to_string();
            let rest = c[3].trim();
            out.push(match &c[1] {
                "done" => Line::Done { id },
                _ => Line::Drop {
                    id,
                    why: (!rest.is_empty()).then(|| rest.to_string()),
                },
            });
            continue;
        }
        let Some(c) = later_re().captures(t) else {
            continue;
        };
        let text = c[3].trim().to_string();
        let cue = match (c.get(1), c.get(2)) {
            (Some(d), _) => parse_date(d.as_str()).map(|()| Cue::Date(d.as_str().to_string())),
            (_, Some(p)) => Place::parse(p.as_str().trim()).map(Cue::Place),
            _ => Ok(Cue::NextSession),
        };
        out.push(match cue.and_then(|cue| check_text(&text).map(|()| cue)) {
            Ok(cue) => Line::Later { cue, text },
            Err(why) => Line::Bad {
                line: t.to_string(),
                why,
            },
        });
    }
    out
}

pub fn check_text(text: &str) -> Result<(), String> {
    let n = text.trim().chars().count();
    if n == 0 {
        return Err("the action is empty".into());
    }
    if n > MAX_TEXT_CHARS {
        return Err(format!(
            "the action is {n} characters; at most {MAX_TEXT_CHARS}"
        ));
    }
    Ok(())
}

/// Text compared for duplicates: case and spacing ignored.
pub fn normalized(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// `YYYY-MM-DD` naming a real day.
pub fn parse_date(s: &str) -> Result<(), String> {
    let bad = || format!("{s:?} is not a date (YYYY-MM-DD)");
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return Err(bad());
    }
    let num = |r: std::ops::Range<usize>| s.get(r).and_then(|x| x.parse::<i64>().ok());
    let (y, m, d) = (
        num(0..4).ok_or_else(bad)?,
        num(5..7).ok_or_else(bad)?,
        num(8..10).ok_or_else(bad)?,
    );
    if !(1..=12).contains(&m) || d < 1 || civil(days_from_civil(y, m, d)) != (y, m, d) {
        return Err(bad());
    }
    Ok(())
}

/// The UTC date of a unix time, `YYYY-MM-DD`.
pub fn utc_date(secs: i64) -> String {
    let (y, m, d) = civil(secs.div_euclid(86_400));
    format!("{y:04}-{m:02}-{d:02}")
}

// Howard Hinnant's civil-from-days and days-from-civil.
fn civil(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Whether an open intention fires at the start of `session` on `today`.
/// Place intentions fire on tool calls instead.
pub fn due_at_start(cue: &Cue, created_session: Option<&str>, session: &str, today: &str) -> bool {
    match cue {
        Cue::NextSession => created_session != Some(session),
        Cue::Date(d) => today >= d.as_str(),
        Cue::Place(_) => false,
    }
}

/// The block shown to the model for intentions that fired.
pub fn render(shown: &[Intention], at_place: bool) -> Option<String> {
    if shown.is_empty() {
        return None;
    }
    let mut o = String::from(if at_place {
        "noesis intention for this place (left by earlier work):\n"
    } else {
        "noesis intentions due in this repo (left by earlier sessions):\n"
    });
    for i in shown {
        let cue = Cue::from_stored(&i.cue_kind, i.cue.as_deref())
            .map(|c| c.describe())
            .unwrap_or_else(|_| i.cue_kind.clone());
        let by = if i.source == "human" {
            ", from the human"
        } else {
            ""
        };
        let _ = writeln!(
            o,
            "- [{}, written {}, {cue}{by}] {}",
            i.id,
            utc_date(i.created_at),
            i.text
        );
    }
    o.push_str(
        "Do them if they still apply and fit the current task; otherwise mention them to the human. Close each with a line `done: <id>`, or `drop: <id> <why>` if it no longer applies.",
    );
    Some(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn later_lines_parse_with_their_cues_outside_fences() {
        let msg = "Shipped.\n\
            - later: rerun the flaky test\n\
            later on 2026-12-03: run `noesis eval gate --days 14`\n\
            `later at path:crates/*/src/store/*.rs: re-add m-dbc71c`\n\
            later at cmd:cargo test: check the lock error\n\
            Later: this is prose, not a line\n\
            ```\nlater: an example in a fence\n```\n\
            later on 2026-02-30: bad date\n\
            done: i-0a1b2c\n\
            * drop: i-ffffff superseded by #18\n\
            done: i-xyz";
        let lines = parse_lines(msg);
        assert_eq!(lines.len(), 7, "{lines:?}");
        assert_eq!(
            lines[0],
            Line::Later {
                cue: Cue::NextSession,
                text: "rerun the flaky test".into()
            }
        );
        assert_eq!(
            lines[1],
            Line::Later {
                cue: Cue::Date("2026-12-03".into()),
                text: "run `noesis eval gate --days 14`".into()
            }
        );
        assert!(
            matches!(&lines[2], Line::Later { cue: Cue::Place(p), text } if p.render() == "path:crates/*/src/store/*.rs" && text == "re-add m-dbc71c"),
            "{:?}",
            lines[2]
        );
        assert!(
            matches!(&lines[3], Line::Later { cue: Cue::Place(p), .. } if p.render() == "cmd:cargo test"),
            "{:?}",
            lines[3]
        );
        assert!(matches!(&lines[4], Line::Bad { why, .. } if why.contains("not a date")));
        assert_eq!(
            lines[5],
            Line::Done {
                id: "i-0a1b2c".into()
            }
        );
        assert_eq!(
            lines[6],
            Line::Drop {
                id: "i-ffffff".into(),
                why: Some("superseded by #18".into())
            }
        );
    }

    #[test]
    fn long_or_empty_actions_are_bad() {
        let long = format!("later: {}", "x".repeat(MAX_TEXT_CHARS + 1));
        assert!(matches!(&parse_lines(&long)[0], Line::Bad { why, .. } if why.contains("at most")));
        assert!(parse_lines("later:   ").is_empty());
    }

    #[test]
    fn dates_round_trip() {
        assert_eq!(utc_date(0), "1970-01-01");
        assert_eq!(utc_date(1_795_382_016), "2026-11-22");
        assert!(parse_date("2028-02-29").is_ok());
        assert!(parse_date("2027-02-29").is_err());
        assert!(parse_date("2026-13-01").is_err());
        assert!(parse_date("26-12-01").is_err());
    }

    #[test]
    fn due_at_start_follows_the_cue() {
        let next = Cue::NextSession;
        assert!(!due_at_start(&next, Some("s1"), "s1", "2026-11-23"));
        assert!(due_at_start(&next, Some("s1"), "s2", "2026-11-23"));
        assert!(due_at_start(&next, None, "s1", "2026-11-23"));
        let date = Cue::Date("2026-12-03".into());
        assert!(!due_at_start(&date, None, "s2", "2026-12-02"));
        assert!(due_at_start(&date, None, "s2", "2026-12-03"));
        let place = Cue::Place(Place::parse("path:a.rs").unwrap());
        assert!(!due_at_start(&place, None, "s2", "2026-12-03"));
    }

    #[test]
    fn the_block_names_ids_and_how_to_close() {
        let i = Intention {
            id: "i-0a1b2c".into(),
            repo_id: "r".into(),
            cue_kind: CUE_DATE.into(),
            cue: Some("2026-12-03".into()),
            text: "Run the gate eval.".into(),
            source: "human".into(),
            arm: "shown".into(),
            state: "open".into(),
            created_session: None,
            created_at: 1_795_382_016,
            closed_at: None,
            reason: None,
            fires: 0,
            judgment: None,
            judged_at: None,
        };
        let b = render(&[i], false).unwrap();
        assert!(b.contains("- [i-0a1b2c, written 2026-11-22, on 2026-12-03, from the human] Run the gate eval."), "{b}");
        assert!(b.contains("`done: <id>`"));
        assert_eq!(render(&[], true), None);
        assert_eq!(normalized("  Run  THE gate "), "run the gate");
    }
}
