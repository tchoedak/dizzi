//! The reviewer's answer: its schema and parsing.

use noesis_contracts::Finding;
use serde_json::Value;

use crate::Severity;

/// The JSON Schema of the reviewer's answer (strict: every field required,
/// null for no line).
pub const OUTPUT_SCHEMA: &str = r#"{
  "type": "object",
  "additionalProperties": false,
  "required": ["findings"],
  "properties": {
    "findings": {
      "type": "array",
      "items": {
        "type": "object",
        "additionalProperties": false,
        "required": ["severity", "file", "line", "summary", "failure_scenario"],
        "properties": {
          "severity": {"type": "string", "enum": ["P0", "P1", "P2", "P3"]},
          "file": {"type": "string"},
          "line": {"type": ["integer", "null"]},
          "summary": {"type": "string"},
          "failure_scenario": {"type": "string"}
        }
      }
    }
  }
}"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsed {
    pub findings: Vec<Finding>,
    /// Items dropped for a bad severity or an empty summary or scenario.
    pub invalid: u64,
}

/// Parses the answer: the JSON object, optionally inside a code fence or
/// after prose. No object, or no `findings` array, is an error; a bad item
/// is dropped and counted.
pub fn parse(text: &str) -> Result<Parsed, String> {
    let start = text.find('{').ok_or("the answer has no JSON object")?;
    let end = text.rfind('}').ok_or("the answer has no JSON object")?;
    let v: Value = serde_json::from_str(&text[start..=end])
        .map_err(|e| format!("the answer is not valid JSON: {e}"))?;
    let items = v
        .get("findings")
        .and_then(Value::as_array)
        .ok_or("the answer has no `findings` array")?;
    let mut out = Parsed {
        findings: Vec::new(),
        invalid: 0,
    };
    for item in items {
        match finding(item) {
            Some(f) => out.findings.push(f),
            None => out.invalid += 1,
        }
    }
    Ok(out)
}

fn finding(v: &Value) -> Option<Finding> {
    let text = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let severity = Severity::parse(v.get("severity")?.as_str()?)?;
    Some(Finding {
        severity: severity.name().to_string(),
        file: text("file").unwrap_or_default(),
        line: v.get("line").and_then(Value::as_u64),
        summary: text("summary")?,
        failure_scenario: text("failure_scenario")?,
    })
}

/// The worst severity among findings, if any.
pub fn worst(findings: &[Finding]) -> Option<Severity> {
    findings
        .iter()
        .filter_map(|f| Severity::parse(&f.severity))
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_schema_is_valid_json() {
        let v: Value = serde_json::from_str(OUTPUT_SCHEMA).unwrap();
        assert_eq!(v["required"][0], "findings");
    }

    #[test]
    fn answers_parse_from_prose_and_bad_items_are_counted() {
        let text = r#"Here it is:
```json
{"findings": [
  {"severity": "P1", "file": "src/a.rs", "line": 12, "summary": "off by one", "failure_scenario": "len 0 panics"},
  {"severity": "P2", "file": "src/b.rs", "line": null, "summary": "x", "failure_scenario": "y"},
  {"severity": "high", "file": "c", "line": 1, "summary": "s", "failure_scenario": "f"},
  {"severity": "P0", "file": "d", "line": 1, "summary": "  ", "failure_scenario": "f"}
]}
```"#;
        let p = parse(text).unwrap();
        assert_eq!(p.invalid, 2);
        assert_eq!(p.findings.len(), 2);
        assert_eq!(p.findings[0].line, Some(12));
        assert_eq!(p.findings[1].line, None);
        assert_eq!(worst(&p.findings), Some(Severity::P1));
    }

    #[test]
    fn a_missing_array_is_an_error() {
        assert!(parse("no json").is_err());
        assert!(parse(r#"{"other": []}"#).is_err());
        assert_eq!(parse(r#"{"findings": []}"#).unwrap().findings, vec![]);
    }
}
