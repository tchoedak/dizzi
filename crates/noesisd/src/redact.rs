//! SecretRedactionTransform: strips credentials from session content before
//! it leaves the log (D8). Pure. The same patterns back the leak gate.
//!
//! Note for tests and fixtures in this repo: never write a literal that
//! matches these patterns; build it at runtime (see the tests below), or the
//! leak gate will block pushes that touch the file.

use std::sync::LazyLock;

use regex::Regex;

struct Rule {
    name: &'static str,
    re: Regex,
    /// Replacement; `$1`/`$2` keep context around the secret value.
    replace: &'static str,
}

static RULES: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    let r = |name, pat: &str, replace| Rule {
        name,
        re: Regex::new(pat).expect("static redaction regex"),
        replace,
    };
    vec![
        r(
            "private-key",
            r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----",
            "[REDACTED private-key]",
        ),
        r(
            "aws-access-key",
            r"\bAKIA[0-9A-Z]{16}\b",
            "[REDACTED aws-access-key]",
        ),
        r(
            "github-token",
            r"\bgh[pousr]_[A-Za-z0-9]{30,}\b",
            "[REDACTED github-token]",
        ),
        r(
            "github-pat",
            r"\bgithub_pat_[A-Za-z0-9_]{40,}\b",
            "[REDACTED github-pat]",
        ),
        r(
            "api-key-sk",
            r"\bsk-(?:ant-|proj-)?[A-Za-z0-9_\-]{20,}",
            "[REDACTED api-key]",
        ),
        r(
            "slack-token",
            r"\bxox[abprs]-[A-Za-z0-9\-]{10,}",
            "[REDACTED slack-token]",
        ),
        r(
            "bearer",
            r"(?i)\b(bearer)\s+[A-Za-z0-9._\-]{20,}",
            "$1 [REDACTED]",
        ),
        r(
            "assignment",
            r#"(?i)\b(api[_-]?key|secret[_-]?key|client[_-]?secret|access[_-]?token|auth[_-]?token|password|passwd)(["']?\s*[:=]\s*["']?)[^\s"'`,;\[]{8,}"#,
            "$1$2[REDACTED]",
        ),
    ]
});

/// Returns the redacted text and how many secrets were replaced.
pub fn redact(text: &str) -> (String, usize) {
    let mut out = text.to_string();
    let mut count = 0;
    for rule in RULES.iter() {
        count += rule.re.find_iter(&out).count();
        out = rule.re.replace_all(&out, rule.replace).into_owned();
    }
    (out, count)
}

/// Names of the rules that match, with a short masked preview of each hit.
pub fn find_secrets(text: &str) -> Vec<String> {
    let mut hits = Vec::new();
    for rule in RULES.iter() {
        for m in rule.re.find_iter(text) {
            let preview: String = m.as_str().chars().take(6).collect();
            hits.push(format!("{} ({preview}...)", rule.name));
        }
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    // Built at runtime so this file never contains a matching literal.
    fn aws() -> String {
        format!("AKIA{}", "ABCDEFGHIJKLMNOP")
    }
    fn gh() -> String {
        format!("ghp_{}", "a".repeat(36))
    }
    fn sk() -> String {
        format!("sk-ant-{}", "x1".repeat(15))
    }

    #[test]
    fn redacts_known_token_shapes() {
        let input = format!("aws={} gh {} key {}", aws(), gh(), sk());
        let (out, n) = redact(&input);
        assert_eq!(n, 3, "{out}");
        assert!(!out.contains(&aws()) && !out.contains(&gh()) && !out.contains(&sk()));
        assert!(out.contains("[REDACTED aws-access-key]"));
    }

    #[test]
    fn redacts_assignments_but_keeps_the_key_name() {
        let input = format!("{}=\"{}\"", "password", "hunter2hunter2");
        let (out, n) = redact(&input);
        assert_eq!(n, 1);
        assert_eq!(out, "password=\"[REDACTED]\"");
    }

    #[test]
    fn leaves_ordinary_text_alone() {
        let input = "max_tokens = 4096; token count 12345678; skip-this-step";
        assert_eq!(redact(input), (input.to_string(), 0));
        assert!(find_secrets(input).is_empty());
    }

    #[test]
    fn find_secrets_reports_rule_names_not_values() {
        let hits = find_secrets(&format!("x {}", gh()));
        assert_eq!(hits.len(), 1);
        assert!(hits[0].starts_with("github-token (ghp_aa..."), "{hits:?}");
    }
}
