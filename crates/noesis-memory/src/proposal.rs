//! What the sleep model answers (new memories, judgments of shown
//! surfacings, revisions of its own memories), and the pure checks each
//! item must pass before it is written (memory.md section 3). The daemon
//! adds the checks that need IO: the verifier holds now, redaction leaves
//! the text unchanged.

use std::collections::{HashMap, HashSet};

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

/// A judgment of one shown surfacing, as the model gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judgment {
    /// `s:<surfacing seq>` from the digest.
    pub surfacing: String,
    /// `used`, `ignored` or `wrong`.
    pub judgment: String,
    pub why: String,
}

/// A change to one of sleep's own memories, as the model gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revision {
    /// `rewrite`, `merge` or `archive`.
    pub action: String,
    pub memory: String,
    /// `merge` only: the memory it is merged into.
    pub into: Option<String>,
    /// `rewrite`: the new text; `merge`: optional new text for `into`.
    pub text: Option<String>,
    pub verifier: Option<String>,
    pub evidence: Vec<String>,
    pub why: String,
}

/// The whole answer. `judgments` and `revisions` may be absent (an answer
/// in the slice 2 shape).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Answer {
    pub memories: Vec<Proposal>,
    pub judgments: Vec<Judgment>,
    pub revisions: Vec<Revision>,
}

pub const JUDGMENTS: [&str; 3] = ["used", "ignored", "wrong"];
pub const ACTIONS: [&str; 3] = ["rewrite", "merge", "archive"];

/// The JSON Schema of the model's final answer (strict: every field
/// required, nulls for absent values).
pub const OUTPUT_SCHEMA: &str = r#"{
  "type": "object",
  "additionalProperties": false,
  "required": ["memories", "judgments", "revisions"],
  "properties": {
    "judgments": {
      "type": "array",
      "items": {
        "type": "object",
        "additionalProperties": false,
        "required": ["surfacing", "judgment", "why"],
        "properties": {
          "surfacing": {"type": "string"},
          "judgment": {"type": "string", "enum": ["used", "ignored", "wrong"]},
          "why": {"type": "string"}
        }
      }
    },
    "revisions": {
      "type": "array",
      "items": {
        "type": "object",
        "additionalProperties": false,
        "required": ["action", "memory", "into", "text", "verifier", "evidence", "why"],
        "properties": {
          "action": {"type": "string", "enum": ["rewrite", "merge", "archive"]},
          "memory": {"type": "string"},
          "into": {"type": ["string", "null"]},
          "text": {"type": ["string", "null"]},
          "verifier": {"type": ["string", "null"]},
          "evidence": {"type": "array", "items": {"type": "string"}},
          "why": {"type": "string"}
        }
      }
    },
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
pub fn parse_output(text: &str) -> Result<Answer, String> {
    let start = text.find('{').ok_or("the answer has no JSON object")?;
    let end = text.rfind('}').ok_or("the answer has no JSON object")?;
    let v: Value = serde_json::from_str(&text[start..=end])
        .map_err(|e| format!("the answer is not valid JSON: {e}"))?;
    let items = v
        .get("memories")
        .and_then(Value::as_array)
        .ok_or("the answer has no `memories` array")?;
    let memories = items
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let f = Fields(m, "memories", i);
            Ok(Proposal {
                place: f.s("place")?,
                cue: f.opt("cue")?,
                text: f.s("text")?,
                verifier: f.opt("verifier")?,
                evidence: f.list("evidence")?,
                why: f.s("why")?,
            })
        })
        .collect::<Result<_, String>>()?;
    let judgments = optional_array(&v, "judgments")?
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let f = Fields(m, "judgments", i);
            Ok(Judgment {
                surfacing: f.s("surfacing")?,
                judgment: f.s("judgment")?,
                why: f.s("why")?,
            })
        })
        .collect::<Result<_, String>>()?;
    let revisions = optional_array(&v, "revisions")?
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let f = Fields(m, "revisions", i);
            Ok(Revision {
                action: f.s("action")?,
                memory: f.s("memory")?,
                into: f.opt("into")?,
                text: f.opt("text")?,
                verifier: f.opt("verifier")?,
                evidence: match m.get("evidence") {
                    None | Some(Value::Null) => vec![],
                    Some(_) => f.list("evidence")?,
                },
                why: f.s("why")?,
            })
        })
        .collect::<Result<_, String>>()?;
    Ok(Answer {
        memories,
        judgments,
        revisions,
    })
}

/// `v[key]` as an array; absent or null is empty, anything else an error.
fn optional_array<'a>(v: &'a Value, key: &str) -> Result<&'a [Value], String> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::Array(a)) => Ok(a),
        Some(_) => Err(format!("`{key}` must be an array")),
    }
}

/// Typed access to one item of an answer array, with errors naming it.
struct Fields<'a>(&'a Value, &'a str, usize);

impl Fields<'_> {
    fn s(&self, k: &str) -> Result<String, String> {
        self.0
            .get(k)
            .and_then(Value::as_str)
            .map(|x| x.trim().to_string())
            .ok_or(format!("{}[{}].{k} must be a string", self.1, self.2))
    }

    fn opt(&self, k: &str) -> Result<Option<String>, String> {
        match self.0.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(x)) if x.trim().is_empty() => Ok(None),
            Some(Value::String(x)) => Ok(Some(x.trim().to_string())),
            Some(_) => Err(format!(
                "{}[{}].{k} must be a string or null",
                self.1, self.2
            )),
        }
    }

    fn list(&self, k: &str) -> Result<Vec<String>, String> {
        self.0
            .get(k)
            .and_then(Value::as_array)
            .ok_or(format!("{}[{}].{k} must be an array", self.1, self.2))?
            .iter()
            .map(|e| e.as_str().map(|x| x.trim().to_string()))
            .collect::<Option<Vec<_>>>()
            .ok_or(format!("{}[{}].{k} must hold strings", self.1, self.2))
    }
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
    check_refs(&p.evidence, ctx)?;
    let place_s = place.render();
    check_text(&p.text, &place_s, ctx, accepted, &[])?;
    Ok(Proposal {
        place: place_s,
        ..p.clone()
    })
}

/// Every cited reference must be in the digest.
fn check_refs(evidence: &[String], ctx: &CheckContext) -> Result<(), String> {
    match evidence.iter().find(|e| !ctx.refs.contains(*e)) {
        Some(bad) => Err(format!("cites {bad:?}, which is not in the digest")),
        None => Ok(()),
    }
}

/// The text is short enough and not a near-duplicate of a memory (other
/// than those in `skip`; archived ones may come back) or of a proposal
/// accepted in this run.
fn check_text(
    text: &str,
    place: &str,
    ctx: &CheckContext,
    accepted: &[Proposal],
    skip: &[&str],
) -> Result<(), String> {
    let len = text.chars().count();
    if len == 0 {
        return Err("empty text".into());
    }
    if len > MAX_TEXT_CHARS {
        return Err(format!(
            "text is {len} characters; the limit is {MAX_TEXT_CHARS}"
        ));
    }
    let dup = |other: &str, other_place: &str| {
        let sim = similarity(text, other);
        (other_place == place && sim >= 0.5) || sim >= 0.8
    };
    if let Some(m) = ctx
        .existing
        .iter()
        .filter(|m| m.state != "archived" && !skip.contains(&m.id.as_str()))
        .find(|m| dup(&m.text, &m.place))
    {
        return Err(if m.state == "rejected" {
            format!("too close to rejected memory {}", m.id)
        } else {
            format!("duplicates memory {}", m.id)
        });
    }
    if accepted.iter().any(|a| dup(&a.text, &a.place)) {
        return Err("duplicates another proposal in this run".into());
    }
    Ok(())
}

/// A judgment must name a shown, not yet judged surfacing from the digest
/// (`surfaced`: reference to memory id) and judge it only once per run.
/// Returns the memory id.
pub fn check_judgment(
    j: &Judgment,
    surfaced: &HashMap<String, String>,
    judged: &HashSet<String>,
) -> Result<String, String> {
    if !JUDGMENTS.contains(&j.judgment.as_str()) {
        return Err(format!(
            "judgment {:?} is not used, ignored or wrong",
            j.judgment
        ));
    }
    let memory = surfaced.get(&j.surfacing).ok_or(format!(
        "{} is not a shown surfacing in the digest",
        j.surfacing
    ))?;
    if judged.contains(&j.surfacing) {
        return Err(format!("{} is judged twice", j.surfacing));
    }
    Ok(memory.clone())
}

/// A revision may change only sleep's own live memories, each once per
/// run. A rewrite or a merge with new text passes the same text checks as
/// a new memory. Human-written memories are never changed by a model; they
/// may only be the target of a merge that leaves their text alone.
pub fn check_revision(
    r: &Revision,
    ctx: &CheckContext,
    accepted: &[Proposal],
    revised: &HashSet<String>,
) -> Result<(), String> {
    if !ACTIONS.contains(&r.action.as_str()) {
        return Err(format!(
            "action {:?} is not rewrite, merge or archive",
            r.action
        ));
    }
    let find = |id: &str| -> Result<&Memory, String> {
        let m = ctx
            .existing
            .iter()
            .find(|m| m.id == id)
            .ok_or(format!("{id} is not a memory in this repo"))?;
        if !crate::reshape::is_live(&m.state) {
            return Err(format!("{id} is {}", m.state));
        }
        if revised.contains(id) {
            return Err(format!("{id} is already revised in this run"));
        }
        Ok(m)
    };
    let own = |m: &Memory| -> Result<(), String> {
        if m.source == "sleep" {
            Ok(())
        } else {
            Err(format!(
                "{} was written by the human; only the human changes its text",
                m.id
            ))
        }
    };
    let m = find(&r.memory)?;
    own(m)?;
    check_refs(&r.evidence, ctx)?;
    if let Some(v) = &r.verifier {
        Verifier::parse(v)?;
    }
    match r.action.as_str() {
        "rewrite" => {
            if r.into.is_some() {
                return Err("a rewrite has no `into`".into());
            }
            let text = r.text.as_deref().ok_or("a rewrite needs the new text")?;
            check_text(text, &m.place, ctx, accepted, &[&m.id])
        }
        "archive" => {
            if r.into.is_some() || r.text.is_some() || r.verifier.is_some() {
                return Err("an archive takes no `into`, text or verifier".into());
            }
            Ok(())
        }
        _ => {
            let into = r.into.as_deref().ok_or("a merge needs `into`")?;
            if into == m.id {
                return Err("a memory cannot merge into itself".into());
            }
            let target = find(into)?;
            match r.text.as_deref() {
                Some(text) => {
                    own(target)?;
                    check_text(text, &target.place, ctx, accepted, &[&m.id, &target.id])
                }
                None if r.verifier.is_some() => {
                    Err("a merge sets a verifier only with new text".into())
                }
                None => Ok(()),
            }
        }
    }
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
/// `max` the most memories it may propose; `judge` whether it also judges
/// surfacings and revises its own memories.
pub fn instructions(digest_path: &str, max: usize, judge: bool) -> String {
    let mut out = format!(
        "You are the offline memory consolidation step of noesis, a coding agent harness. \
Read the digest at {digest_path}. It lists moments from recent coding agent sessions in this \
repository (the current directory): the human's prompts, the agent's wrong predictions, checks \
that failed and were then fixed, turns the evidence gate blocked, and memories that were shown to \
the agent. Also read AGENTS.md and CLAUDE.md here if they exist. You may read any file in the \
repository to ground what you propose. Do not modify anything.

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
"
    );
    if judge {
        out.push_str(
            "
Judge every MEMORY SHOWN entry in the digest by what the agent did in that turn:
- `used`: the agent acted on it (followed it, avoided the pitfall it names, or cited it).
- `ignored`: it was not relevant to what the agent was doing, or the agent did not act on it.
- `wrong`: it is false or misleading for this code now, or it led the agent astray.
Give each judgment with `surfacing` set to its reference (`s:<n>`) and a one-sentence `why`. \
Judge only from what the digest and the code show; when unsure, say `ignored`.

You may also revise memories marked `sleep-written` in the digest (never human-written ones):
- `rewrite`: replace its text and verifier (give both in full; a null verifier removes it), \
when it is stale or partly wrong but the place still needs a memory.
- `merge`: fold it into another memory (`into`) that says the same; give new text for `into` \
only if `into` is sleep-written and the merged claim needs it.
- `archive`: retire it, when it is wrong and not worth rewriting.
Revisions cite digest references in `evidence` when there are any, and give a `why`.
",
        );
    }
    out.push_str(if judge {
        "
Answer with only a JSON object: {\"memories\": [{\"place\": ..., \"cue\": ..., \"text\": ..., \
\"verifier\": ..., \"evidence\": [...], \"why\": ...}], \"judgments\": [{\"surfacing\": ..., \
\"judgment\": ..., \"why\": ...}], \"revisions\": [{\"action\": ..., \"memory\": ..., \"into\": ..., \
\"text\": ..., \"verifier\": ..., \"evidence\": [...], \"why\": ...}]}."
    } else {
        "
Answer with only a JSON object: {\"memories\": [{\"place\": ..., \"cue\": ..., \"text\": ..., \
\"verifier\": ..., \"evidence\": [...], \"why\": ...}], \"judgments\": [], \"revisions\": []}."
    });
    out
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
            ..Memory::default()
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
        let a = parse_output(&answer).unwrap();
        assert_eq!(a.memories, vec![proposal("path:a.rs", "Use x.", &["e:1"])]);
        // The slice 2 shape: no judgments or revisions.
        assert_eq!(
            parse_output("{\"memories\": []}").unwrap(),
            Answer::default()
        );
        for bad in [
            "no json",
            "{\"memories\": 3}",
            "{\"memories\": [{\"place\": 1}]}",
            "{\"memories\": [{\"place\": \"p\", \"cue\": 2, \"text\": \"t\", \"verifier\": null, \"evidence\": [], \"why\": \"\"}]}",
            "{\"memories\": [], \"judgments\": 1}",
            "{\"memories\": [], \"judgments\": [{\"surfacing\": \"s:1\"}]}",
            "{\"memories\": [], \"revisions\": [{\"action\": \"archive\", \"memory\": 3, \"why\": \"w\"}]}",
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
    fn judgments_and_revisions_parse() {
        let a = parse_output(
            &json!({"memories": [],
                "judgments": [{"surfacing": "s:4", "judgment": "used", "why": "followed it"}],
                "revisions": [{"action": "merge", "memory": "m-2", "into": "m-1", "text": null,
                    "verifier": null, "evidence": [], "why": "same claim"}]})
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            a.judgments,
            vec![Judgment {
                surfacing: "s:4".into(),
                judgment: "used".into(),
                why: "followed it".into()
            }]
        );
        assert_eq!(a.revisions[0].into.as_deref(), Some("m-1"));
        assert_eq!(a.revisions[0].text, None);
    }

    #[test]
    fn judgments_must_name_a_shown_surfacing_once() {
        let surfaced: HashMap<String, String> = [("s:4".to_string(), "m-1".to_string())].into();
        let j = |s: &str, v: &str| Judgment {
            surfacing: s.into(),
            judgment: v.into(),
            why: "w".into(),
        };
        let none = HashSet::new();
        assert_eq!(
            check_judgment(&j("s:4", "used"), &surfaced, &none).unwrap(),
            "m-1"
        );
        assert!(check_judgment(&j("s:5", "used"), &surfaced, &none)
            .unwrap_err()
            .contains("not a shown surfacing"));
        assert!(check_judgment(&j("s:4", "great"), &surfaced, &none)
            .unwrap_err()
            .contains("not used, ignored or wrong"));
        let done: HashSet<String> = ["s:4".to_string()].into();
        assert!(check_judgment(&j("s:4", "wrong"), &surfaced, &done)
            .unwrap_err()
            .contains("twice"));
    }

    #[test]
    fn revisions_touch_only_sleeps_own_live_memories() {
        let refs: HashSet<String> = ["e:1".to_string()].into();
        let files = vec!["src/db.rs".to_string()];
        let mine = |id: &str, text: &str, state: &str| Memory {
            source: "sleep".into(),
            ..memory(id, "path:src/db.rs", text, state)
        };
        let existing = vec![
            mine("m-1", "Call migrate() on open, every time.", "active"),
            mine("m-2", "Tables are made by migrate on open.", "stale"),
            memory(
                "m-h",
                "cmd:cargo test",
                "The e2e tests bind a socket.",
                "active",
            ),
            mine("m-old", "Old.", "archived"),
            mine(
                "m-other",
                "Store tests share one temp dir per test.",
                "probation",
            ),
        ];
        let ctx = CheckContext {
            refs: &refs,
            files: &files,
            existing: &existing,
        };
        let rev = |action: &str, memory: &str, into: Option<&str>, text: Option<&str>| Revision {
            action: action.into(),
            memory: memory.into(),
            into: into.map(String::from),
            text: text.map(String::from),
            verifier: None,
            evidence: vec![],
            why: "w".into(),
        };
        let none = HashSet::new();
        let ok = |r: Revision| check_revision(&r, &ctx, &[], &none);
        let err = |r: Revision| check_revision(&r, &ctx, &[], &none).unwrap_err();

        ok(rev(
            "rewrite",
            "m-2",
            None,
            Some("Tables are created by migrate() in open()."),
        ))
        .unwrap();
        ok(rev("archive", "m-2", None, None)).unwrap();
        ok(rev("merge", "m-2", Some("m-1"), None)).unwrap();
        // A human memory can take a merge that leaves its text alone.
        ok(rev("merge", "m-2", Some("m-h"), None)).unwrap();

        assert!(err(rev("rewrite", "m-h", None, Some("x"))).contains("written by the human"));
        assert!(err(rev("merge", "m-2", Some("m-h"), Some("x"))).contains("written by the human"));
        assert!(err(rev("archive", "m-old", None, None)).contains("is archived"));
        assert!(err(rev("archive", "m-9", None, None)).contains("not a memory in this repo"));
        assert!(err(rev("rewrite", "m-2", None, None)).contains("needs the new text"));
        assert!(err(rev("merge", "m-2", None, None)).contains("needs `into`"));
        assert!(err(rev("merge", "m-2", Some("m-2"), None)).contains("into itself"));
        assert!(err(rev("archive", "m-2", None, Some("x"))).contains("takes no"));
        assert!(err(rev("prune", "m-2", None, None)).contains("not rewrite"));
        // A rewrite may restate itself, not another memory.
        assert!(err(rev(
            "rewrite",
            "m-2",
            None,
            Some("Call migrate() on open, every single time.")
        ))
        .contains("duplicates memory m-1"));
        let mut cites = rev("archive", "m-2", None, None);
        cites.evidence = vec!["e:9".into()];
        assert!(err(cites).contains("not in the digest"));
        let done: HashSet<String> = ["m-2".to_string()].into();
        assert!(
            check_revision(&rev("archive", "m-2", None, None), &ctx, &[], &done)
                .unwrap_err()
                .contains("already revised")
        );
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
