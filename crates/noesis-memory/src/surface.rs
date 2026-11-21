//! Selecting and rendering memories for one tool call (4.1, 4.2), and the
//! withheld arm that measures whether they help (memory.md section 6).

use std::cmp::Ordering;

use noesis_contracts::Memory;
use noesis_episodes::tree::Fingerprint;
use regex::RegexBuilder;

/// Strongest first; among equals the oldest, then by id, so the order is
/// stable.
pub fn rank(memories: &mut [Memory]) {
    memories.sort_by(|a, b| {
        b.weight
            .partial_cmp(&a.weight)
            .unwrap_or(Ordering::Equal)
            .then(a.created_at.cmp(&b.created_at))
            .then(a.id.cmp(&b.id))
    });
}

/// Whether the memory's cue, if any, matches the tool output
/// (case-insensitive). A memory without a cue always matches.
pub fn cue_matches(cue: Option<&str>, output: &str) -> Result<bool, regex::Error> {
    match cue {
        None => Ok(true),
        Some(c) => Ok(RegexBuilder::new(c)
            .case_insensitive(true)
            .build()?
            .is_match(output)),
    }
}

/// Whether this memory is withheld in this session. A hash of the session
/// and memory, so the draw is independent of what happens in the turn and
/// the same on a retried hook. `rate` is clamped to `[0, 1]`.
pub fn withheld(session_id: &str, memory_id: &str, rate: f64) -> bool {
    let mut fp = Fingerprint::default();
    fp.field(session_id.as_bytes());
    fp.field(memory_id.as_bytes());
    let draw = u64::from_str_radix(&fp.hex(), 16).unwrap_or(0) as f64 / u64::MAX as f64;
    draw < rate.clamp(0.0, 1.0)
}

/// The block added to the model's context. Each line names the memory's
/// id and place, and says when the human has not reviewed it yet.
pub fn render(shown: &[Memory]) -> Option<String> {
    if shown.is_empty() {
        return None;
    }
    let mut out = String::from("noesis memory (from earlier work in this repo):");
    for m in shown {
        let unreviewed = if m.state == "probation" {
            ", unreviewed"
        } else {
            ""
        };
        out.push_str(&format!(
            "\n- {} [{}, {}{unreviewed}]",
            m.text, m.id, m.place
        ));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem(id: &str, weight: f64, created_at: i64) -> Memory {
        Memory {
            id: id.into(),
            repo_id: "r".into(),
            place: "path:a.rs".into(),
            cue: None,
            text: "t".into(),
            verifier: None,
            weight,
            state: "active".into(),
            source: "human".into(),
            created_at,
            shown: 0,
            withheld: 0,
            evidence: vec![],
            ..Memory::default()
        }
    }

    #[test]
    fn strongest_then_oldest_first() {
        let mut v = vec![mem("c", 0.5, 1), mem("b", 1.0, 2), mem("a", 1.0, 1)];
        rank(&mut v);
        let ids: Vec<&str> = v.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c"]);
    }

    #[test]
    fn cues_match_case_insensitively_and_bad_ones_are_errors() {
        assert!(cue_matches(None, "").unwrap());
        assert!(cue_matches(Some("database is locked"), "Error: Database is LOCKED").unwrap());
        assert!(!cue_matches(Some("locked"), "ok").unwrap());
        assert!(cue_matches(Some("("), "x").is_err());
    }

    #[test]
    fn the_withheld_draw_is_stable_and_follows_the_rate() {
        assert!(!withheld("s", "m", 0.0));
        assert!(withheld("s", "m", 1.0));
        assert_eq!(withheld("s", "m", 0.3), withheld("s", "m", 0.3));
        let n = (0..2000)
            .filter(|i| withheld(&format!("s{i}"), "m-1", 0.3))
            .count();
        assert!((500..700).contains(&n), "{n} of 2000 withheld at 0.3");
    }

    #[test]
    fn rendering_names_place_and_id_and_marks_unreviewed() {
        assert_eq!(render(&[]), None);
        let mut m = mem("m-1", 1.0, 0);
        m.text = "Use the pool.".into();
        let mut p = mem("m-2", 0.3, 0);
        p.text = "Close it.".into();
        p.state = "probation".into();
        assert_eq!(
            render(&[m, p]).unwrap(),
            "noesis memory (from earlier work in this repo):\n- Use the pool. [m-1, path:a.rs]\n- Close it. [m-2, path:a.rs, unreviewed]"
        );
    }
}
