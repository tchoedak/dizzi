//! What the sleep model proposes, and the pure checks every proposal must
//! pass before it is written (memory.md section 3). The daemon adds the
//! checks that need IO: the verifier holds now, redaction leaves the text
//! unchanged.

use std::collections::HashSet;

use noesis_contracts::Memory;
use serde_json::Value;

use crate::place::{glob_match, Place};
use crate::surface::cue_matches;
use crate::verifier::Verifier;

pub const MAX_TEXT_CHARS: usize = 280;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    pub place: String,
    pub cue: Option<String>,
    pub text: String,
    pub verifier: Option<String>,
    pub evidence: Vec<String>,
    pub why: String,
}

/// The JSON Schema of the model's final answer (strict: every field
/// required, nulls for absent values).
pub const OUTPUT_SCHEMA: &str = r#"{
  "type": "object",
  "additionalProperties": false,
  "required": ["memories"],
  "properties": {
    "memories": {
      "type": "array",
      "items": {
        "type": "object",
        "additionalProperties": false,
        "required": ["place", "cue", "text", "verifier", "evidence", "why"],
        "properties": {
          "place": {"type": "string"},
          "cue": {"type": ["string", "null"]},
          "text": {"type": "string"},
          "verifier": {"type": ["string", "null"]},
          "evidence": {"type": "array", "items": {"type": "string"}},
          "why": {"type": "string"}
        }
      }
    }
  }
}"#;

/// Parses the model's answer: the JSON object, optionally inside a code
/// fence or after prose. A malformed answer is an error for the whole run.
pub fn parse_output(text: &str) -> Result<Vec<Proposal>, String> {
    let start = text.find('{').ok_or("the answer has no JSON object")?;
    let end = text.rfind('}').ok_or("the answer has no JSON object")?;
    let v: Value = serde_json::from_str(&text[start..=end])
        .map_err(|e| format!("the answer is not valid JSON: {e}"))?;
    let items = v
        .get("memories")
        .and_then(Value::as_array)
        .ok_or("the answer has no `memories` array")?;
    items
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let s = |k: &str| -> Result<String, String> {
                m.get(k)
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .ok_or(format!("memories[{i}].{k} must be a string"))
            };
            let opt = |k: &str| -> Result<Option<String>, String> {
                match m.get(k) {
                    None | Some(Value::Null) => Ok(None),
                    Some(Value::String(x)) if x.trim().is_empty() => Ok(None),
                    Some(Value::String(x)) => Ok(Some(x.trim().to_string())),
                    Some(_) => Err(format!("memories[{i}].{k} must be a string or null")),
                }
            };
            let evidence = m
                .get("evidence")
                .and_then(Value::as_array)
                .ok_or(format!("memories[{i}].evidence must be an array"))?
                .iter()
                .map(|e| e.as_str().map(|x| x.trim().to_string()))
                .collect::<Option<Vec<_>>>()
                .ok_or(format!("memories[{i}].evidence must hold strings"))?;
            Ok(Proposal {
                place: s("place")?.trim().to_string(),
                cue: opt("cue")?,
                text: s("text")?.trim().to_string(),
                verifier: opt("verifier")?,
                evidence,
                why: s("why")?.trim().to_string(),
            })
        })
        .collect()
}

/// What a proposal is checked against.
pub struct CheckContext<'a> {
    /// Every reference in the digest the model was given.
    pub refs: &'a HashSet<String>,
    /// Repo-relative files.
    pub files: &'a [String],
    /// Memories already in the repo, rejected ones included.
    pub existing: &'a [Memory],
}

/// The pure checks. On success the proposal comes back with its place in
/// canonical form.
pub fn check(p: &Proposal, ctx: &CheckContext, accepted: &[Proposal]) -> Result<Proposal, String> {
    let len = p.text.chars().count();
    if len == 0 {
        return Err("empty text".into());
    }
    if len > MAX_TEXT_CHARS {
        return Err(format!(
            "text is {len} characters; the limit is {MAX_TEXT_CHARS}"
        ));
    }
    let place = Place::parse(&p.place)?;
    if let Place::Path(pattern) = &place {
        if !ctx.files.iter().any(|f| glob_match(pattern, f)) {
            return Err(format!(
                "place {} matches no file in the repo",
                place.render()
            ));
        }
    }
    if let Some(c) = &p.cue {
        cue_matches(Some(c), "").map_err(|e| format!("bad cue: {e}"))?;
    }
    if let Some(v) = &p.verifier {
        Verifier::parse(v)?;
    }
    if p.evidence.is_empty() {
        return Err("cites no evidence".into());
    }
    if let Some(bad) = p.evidence.iter().find(|e| !ctx.refs.contains(*e)) {
        return Err(format!("cites {bad:?}, which is not in the digest"));
    }
    let place_s = place.render();
    let dup = |text: &str, other_place: &str| {
        let sim = similarity(&p.text, text);
        (other_place == place_s && sim >= 0.5) || sim >= 0.8
    };
    if let Some(m) = ctx.existing.iter().find(|m| dup(&m.text, &m.place)) {
        return Err(if m.state == "rejected" {
            format!("too close to rejected memory {}", m.id)
        } else {
            format!("duplicates memory {}", m.id)
        });
    }
    if accepted.iter().any(|a| dup(&a.text, &a.place)) {
        return Err("duplicates another proposal in this run".into());
    }
    Ok(Proposal {
        place: place_s,
        ..p.clone()
    })
}

/// Jaccard similarity of the two texts' lowercase word sets.
pub fn similarity(a: &str, b: &str) -> f64 {
    let words = |s: &str| -> HashSet<String> {
        s.split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect()
    };
    let (a, b) = (words(a), words(b));
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    a.intersection(&b).count() as f64 / a.union(&b).count() as f64
}

/// Instructions for the sleep model. `digest_path` is the digest file;
/// `max` the most memories it may propose.
pub fn instructions(digest_path: &str, max: usize) -> String {
    format!(
        "You are the offline memory consolidation step of noesis, a coding agent harness. \
Read the digest at {digest_path}. It lists moments from recent coding agent sessions in this \
repository (the current directory): the human's prompts, the agent's wrong predictions, checks \
that failed and were then fixed, and turns the evidence gate blocked. Also read AGENTS.md and \
CLAUDE.md here if they exist. You may read any file in the repository to ground what you \
propose. Do not modify anything.

Propose at most {max} memories that would have saved a future agent working here from a mistake \
or a wasted step the digest shows. A memory is one short claim (at most {MAX_TEXT_CHARS} \
characters), true about this codebase, attached to the place where an agent needs it:
- place: `path:<repo-relative path or glob>` (it must match a file that exists) or \
`cmd:<command prefix>` such as `cmd:cargo test`. The memory is shown when an agent reads, edits \
or runs something at that place, so choose the narrowest place where it matters.
- cue: null, or a regex that must also match the tool output (for memories about one error).
- verifier: null, or a check that the claim still holds: `exists:<path>`, \
`contains:<path>:<regex>` or `absent:<path>:<regex>`. It must pass now. Prefer one when the \
claim is about code.
- evidence: the bracketed references from the digest that show why, e.g. `e:toolu_01...` or \
`p:abcd1234:3`. Only references that appear in the digest.
- why: one sentence on what went wrong without this memory.

Good memories are facts or pitfalls specific to this code that an agent would not know from \
reading the file in front of it. Do not propose: anything AGENTS.md or CLAUDE.md already says, \
anything in the digest's existing or rejected memories, generic advice (\"run the tests\"), \
facts about one session or task, the human's preferences about process, or secrets. Proposing \
nothing is a good answer when nothing qualifies.

Answer with only a JSON object: {{\"memories\": [{{\"place\": ..., \"cue\": ..., \"text\": ..., \
\"verifier\": ..., \"evidence\": [...], \"why\": ...}}]}}."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn memory(id: &str, place: &str, text: &str, state: &str) -> Memory {
        Memory {
            id: id.into(),
            repo_id: "r".into(),
            place: place.into(),
            cue: None,
            text: text.into(),
            verifier: None,
            weight: 1.0,
            state: state.into(),
            source: "human".into(),
            created_at: 0,
            shown: 0,
            withheld: 0,
            evidence: vec![],
        }
    }

    fn proposal(place: &str, text: &str, evidence: &[&str]) -> Proposal {
        Proposal {
            place: place.into(),
            cue: None,
            text: text.into(),
            verifier: None,
            evidence: evidence.iter().map(|e| e.to_string()).collect(),
            why: "w".into(),
        }
    }

    #[test]
    fn answers_parse_from_fences_and_bad_ones_fail_whole() {
        let answer = format!(
            "Here you go:\n```json\n{}\n```",
            json!({"memories": [{"place": "path:a.rs", "cue": null, "text": " Use x. ",
                "verifier": "", "evidence": ["e:1"], "why": "w"}]})
        );
        let ps = parse_output(&answer).unwrap();
        assert_eq!(ps, vec![proposal("path:a.rs", "Use x.", &["e:1"])]);
        assert_eq!(parse_output("{\"memories\": []}").unwrap(), vec![]);
        for bad in [
            "no json",
            "{\"memories\": 3}",
            "{\"memories\": [{\"place\": 1}]}",
            "{\"memories\": [{\"place\": \"p\", \"cue\": 2, \"text\": \"t\", \"verifier\": null, \"evidence\": [], \"why\": \"\"}]}",
        ] {
            assert!(parse_output(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn proposals_must_be_grounded_new_and_well_formed() {
        let refs: HashSet<String> = ["e:1".to_string(), "p:s:1".to_string()].into();
        let files = vec!["src/db.rs".to_string()];
        let existing = vec![
            memory(
                "m-1",
                "path:src/db.rs",
                "Call migrate() on open, every time.",
                "active",
            ),
            memory(
                "m-2",
                "cmd:cargo test",
                "Stop the daemon before running the e2e tests here.",
                "rejected",
            ),
        ];
        let ctx = CheckContext {
            refs: &refs,
            files: &files,
            existing: &existing,
        };
        let ok = proposal(
            "path:./src/*.rs",
            "Store tables are created in open().",
            &["e:1"],
        );
        assert_eq!(check(&ok, &ctx, &[]).unwrap().place, "path:src/*.rs");

        let err = |p: Proposal, acc: &[Proposal]| check(&p, &ctx, acc).unwrap_err();
        assert!(err(proposal("path:src/nope.rs", "x", &["e:1"]), &[]).contains("matches no file"));
        assert!(err(proposal("path:src/db.rs", "x", &[]), &[]).contains("no evidence"));
        assert!(err(proposal("path:src/db.rs", "x", &["e:9"]), &[]).contains("not in the digest"));
        assert!(err(proposal("path:src/db.rs", &"x".repeat(281), &["e:1"]), &[]).contains("limit"));
        assert!(err(proposal("src/db.rs", "x", &["e:1"]), &[]).contains("must start with"));
        assert!(err(
            proposal("path:src/db.rs", "Always call migrate() on open.", &["e:1"]),
            &[]
        )
        .contains("duplicates memory m-1"));
        assert!(err(
            proposal(
                "cmd:cargo test",
                "Stop the daemon before running the e2e tests here.",
                &["p:s:1"]
            ),
            &[]
        )
        .contains("rejected memory m-2"));
        assert!(err(ok.clone(), std::slice::from_ref(&ok)).contains("another proposal"));
        let mut bad_verifier = ok.clone();
        bad_verifier.verifier = Some("run:cargo test".into());
        assert!(err(bad_verifier, &[]).contains("unknown verifier"));
    }

    #[test]
    fn similarity_is_word_overlap() {
        assert_eq!(similarity("Use the pool", "use the POOL."), 1.0);
        assert!(similarity("Call migrate() on open", "Always call migrate() on open") >= 0.8);
        assert!(similarity("Call migrate() on open", "Tests need a running daemon") < 0.2);
    }

    #[test]
    fn the_schema_is_valid_json() {
        let v: Value = serde_json::from_str(OUTPUT_SCHEMA).unwrap();
        assert_eq!(
            v["properties"]["memories"]["items"]["required"]
                .as_array()
                .unwrap()
                .len(),
            6
        );
    }
}
