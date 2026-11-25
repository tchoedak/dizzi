//! The intention judge (intentions.md section 7): whether a fired intention
//! was done, judged the same way on both arms from the repo and the
//! human's prompts, so the withheld comparison is fair.

use std::collections::HashSet;
use std::fmt::Write;

use noesis_contracts::Intention;
use serde_json::Value;

use crate::utc_date;

pub const JUDGMENTS: [&str; 3] = ["done", "not-done", "obsolete"];

/// An intention is judged until this long after it first fired; one not
/// judged done by then counts as not done.
pub const JUDGE_WINDOW_SECS: i64 = 8 * 86_400;

/// Prompts given to the judge, and their longest excerpt.
pub const MAX_PROMPTS: usize = 30;
pub const PROMPT_CHARS: usize = 300;

pub const OUTPUT_SCHEMA: &str = r#"{
  "type": "object",
  "additionalProperties": false,
  "required": ["judgments"],
  "properties": {
    "judgments": {
      "type": "array",
      "items": {
        "type": "object",
        "additionalProperties": false,
        "required": ["intention", "judgment", "why"],
        "properties": {
          "intention": {"type": "string"},
          "judgment": {"type": "string", "enum": ["done", "not-done", "obsolete"]},
          "why": {"type": "string"}
        }
      }
    }
  }
}"#;

/// One intention to judge, with when it first fired.
#[derive(Debug, Clone)]
pub struct ToJudge {
    pub intention: Intention,
    pub first_fired_at: i64,
}

/// The judge's instructions for one repo. Arms and sources are not shown:
/// the judge must not know which intentions the agent was reminded of.
pub fn instructions(items: &[ToJudge], prompts: &[(i64, String)], schema_path: &str) -> String {
    let mut o = String::from(
        "You are checking, for noesis (a coding agent harness), whether work that was left for later in this repository (the current directory) has since been done. You are read-only: do not modify anything.\n\nFor each intention below, decide from the repository and the human's prompts:\n- `done`: the work it describes has been done since it was written (look at `git log --since=<date>`, `git diff`, `git status` and the files it concerns).\n- `obsolete`: it no longer applies (the code it concerns is gone, or it was superseded).\n- `not-done`: neither. When the evidence is unclear, say `not-done`.\nGive a one-sentence `why` citing what you checked.\n\n## Intentions\n",
    );
    for t in items {
        let i = &t.intention;
        let _ = writeln!(
            o,
            "- {} (written {}, first due {}): {}",
            i.id,
            utc_date(i.created_at),
            utc_date(t.first_fired_at),
            i.text
        );
    }
    if !prompts.is_empty() {
        let _ = writeln!(o, "\n## The human's prompts in this repo since then\n");
        for (at, text) in prompts.iter().rev().take(MAX_PROMPTS).rev() {
            let t: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
            let cut: String = t.chars().take(PROMPT_CHARS).collect();
            let _ = writeln!(o, "- {}: {cut}", utc_date(*at));
        }
    }
    let _ = write!(
        o,
        "\nAnswer with JSON only, matching the schema in {schema_path}: {{\"judgments\": [{{\"intention\": <id>, \"judgment\": ..., \"why\": ...}}]}}, one per intention."
    );
    o
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judgment {
    pub id: String,
    pub judgment: String,
    pub why: String,
}

/// Parses the answer. Judgments of intentions not asked about, repeated
/// ones and bad values are dropped with a reason.
pub fn parse(text: &str, asked: &HashSet<String>) -> Result<(Vec<Judgment>, Vec<String>), String> {
    let start = text.find('{').ok_or("the answer has no JSON object")?;
    let end = text.rfind('}').ok_or("the answer has no JSON object")?;
    let v: Value = serde_json::from_str(&text[start..=end])
        .map_err(|e| format!("the answer is not valid JSON: {e}"))?;
    let items = v
        .get("judgments")
        .and_then(Value::as_array)
        .ok_or("the answer has no `judgments` array")?;
    let mut out = Vec::new();
    let mut dropped = Vec::new();
    let mut seen = HashSet::new();
    for item in items {
        let s = |k: &str| item.get(k).and_then(Value::as_str).map(str::trim);
        let (Some(id), Some(judgment)) = (s("intention"), s("judgment")) else {
            dropped.push("a judgment without an intention or a judgment".into());
            continue;
        };
        if !asked.contains(id) {
            dropped.push(format!("{id} was not asked about"));
        } else if !JUDGMENTS.contains(&judgment) {
            dropped.push(format!("{id}: unknown judgment {judgment:?}"));
        } else if !seen.insert(id.to_string()) {
            dropped.push(format!("{id} was judged twice"));
        } else {
            out.push(Judgment {
                id: id.to_string(),
                judgment: judgment.to_string(),
                why: s("why").unwrap_or_default().to_string(),
            });
        }
    }
    Ok((out, dropped))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str) -> ToJudge {
        ToJudge {
            intention: Intention {
                id: id.into(),
                repo_id: "r".into(),
                cue_kind: "next-session".into(),
                cue: None,
                text: "add a line to docs/guide.md".into(),
                source: "agent".into(),
                arm: "withheld".into(),
                state: "open".into(),
                created_session: None,
                created_at: 1_795_382_016,
                closed_at: None,
                reason: None,
                fires: 1,
                judgment: None,
                judged_at: None,
            },
            first_fired_at: 1_795_468_416,
        }
    }

    #[test]
    fn the_brief_hides_the_arm_and_lists_prompts() {
        let s = instructions(
            &[item("i-0a1b2c")],
            &[(1_795_468_416, "please   update the guide".into())],
            "/run/schema.json",
        );
        assert!(
            s.contains("- i-0a1b2c (written 2026-11-22, first due 2026-11-23): add a line"),
            "{s}"
        );
        assert!(s.contains("- 2026-11-23: please update the guide"), "{s}");
        assert!(!s.contains("withheld") && !s.contains("agent\""), "{s}");
        assert!(s.contains("/run/schema.json"));
        let v: Value = serde_json::from_str(OUTPUT_SCHEMA).unwrap();
        assert_eq!(v["required"][0], "judgments");
    }

    #[test]
    fn only_asked_valid_unique_judgments_are_kept() {
        let asked: HashSet<String> = ["i-000001".to_string(), "i-000002".to_string()].into();
        let (ok, dropped) = parse(
            r#"Here: {"judgments": [
              {"intention": "i-000001", "judgment": "done", "why": "commit abc adds it"},
              {"intention": "i-000001", "judgment": "obsolete", "why": "x"},
              {"intention": "i-000002", "judgment": "maybe", "why": "x"},
              {"intention": "i-999999", "judgment": "done", "why": "x"}
            ]}"#,
            &asked,
        )
        .unwrap();
        assert_eq!(ok.len(), 1);
        assert_eq!(
            (ok[0].id.as_str(), ok[0].judgment.as_str()),
            ("i-000001", "done")
        );
        assert_eq!(dropped.len(), 3, "{dropped:?}");
        assert!(parse("nothing", &asked).is_err());
    }
}
