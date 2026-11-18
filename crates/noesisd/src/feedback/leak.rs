//! BundleLeakGate: decides whether outgoing text (diff, commit messages,
//! reply) may be pushed. Pure; the caller filters candidate spans that
//! already exist in the public base tree.

use std::collections::BTreeSet;

use crate::redact::find_secrets;

/// Brief lines at least this long count as identifiable verbatim content.
pub const MIN_SPAN_CHARS: usize = 60;

#[derive(Debug, PartialEq, Eq)]
pub enum LeakVerdict {
    Allow,
    Deny { reasons: Vec<String> },
}

/// Lines added by a unified diff (without the leading `+`).
pub fn added_lines(diff: &str) -> String {
    diff.lines()
        .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
        .map(|l| &l[1..])
        .collect::<Vec<_>>()
        .join("\n")
}

/// Long lines of private text that appear inside the outgoing text.
pub fn verbatim_candidates(outgoing: &str, private: &str) -> Vec<String> {
    let spans: BTreeSet<&str> = private
        .lines()
        .map(str::trim)
        .filter(|l| l.chars().count() >= MIN_SPAN_CHARS)
        .collect();
    spans
        .into_iter()
        .filter(|span| outgoing.contains(span))
        .map(str::to_string)
        .collect()
}

pub fn decide(verbatim_hits: &[String], outgoing: &str) -> LeakVerdict {
    let mut reasons: Vec<String> = verbatim_hits
        .iter()
        .map(|h| {
            format!(
                "verbatim session text: {}...",
                h.chars().take(40).collect::<String>()
            )
        })
        .collect();
    reasons.extend(
        find_secrets(outgoing)
            .into_iter()
            .map(|s| format!("secret pattern: {s}")),
    );
    if reasons.is_empty() {
        LeakVerdict::Allow
    } else {
        LeakVerdict::Deny { reasons }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIVATE_LINE: &str =
        "SELECT position_size FROM accounts WHERE strategy = 'momentum' AND live = true";

    #[test]
    fn added_lines_skips_headers_and_removals() {
        let diff = "+++ b/x\n-old\n+new line\n context\n+second";
        assert_eq!(added_lines(diff), "new line\nsecond");
    }

    #[test]
    fn long_private_lines_in_outgoing_are_flagged() {
        let private = format!("short line\n  {PRIVATE_LINE}  \n");
        let outgoing = format!("fn t() {{ let q = \"{PRIVATE_LINE}\"; }}");
        let hits = verbatim_candidates(&outgoing, &private);
        assert_eq!(hits, vec![PRIVATE_LINE.to_string()]);
        assert!(matches!(decide(&hits, &outgoing), LeakVerdict::Deny { .. }));
    }

    #[test]
    fn short_overlap_and_clean_text_pass() {
        let private = "short line\nok\n";
        let outgoing = "short line appears here";
        let hits = verbatim_candidates(outgoing, private);
        assert!(hits.is_empty());
        assert_eq!(decide(&hits, outgoing), LeakVerdict::Allow);
    }

    #[test]
    fn secrets_in_outgoing_deny_even_without_verbatim_hits() {
        let outgoing = format!("token: ghp_{}", "b".repeat(36));
        match decide(&[], &outgoing) {
            LeakVerdict::Deny { reasons } => assert!(reasons[0].contains("github-token")),
            other => panic!("expected deny, got {other:?}"),
        }
    }
}
