//! Verifiers (4.3): declarative checks that a memory still holds. No shell
//! commands: a model-written command run unattended is what P6 forbids, and
//! a regex over a file covers "this is still how the code is" claims.

use regex::Regex;

use crate::place::repo_path;

#[derive(Debug, Clone)]
pub enum Verifier {
    /// The file exists.
    Exists(String),
    /// The file exists and matches the regex.
    Contains(String, Regex),
    /// The file is missing or does not match the regex.
    Absent(String, Regex),
}

impl Verifier {
    /// Parses `exists:<path>`, `contains:<path>:<regex>` or
    /// `absent:<path>:<regex>`. Paths are repo-relative, without globs.
    pub fn parse(s: &str) -> Result<Verifier, String> {
        let (kind, rest) = s
            .split_once(':')
            .ok_or_else(|| format!("verifier {s:?} must be exists:, contains: or absent:"))?;
        let path = |p: &str| -> Result<String, String> {
            if p.contains(['*', '?']) {
                return Err(format!(
                    "verifier path {p:?} must name one file, not a glob"
                ));
            }
            repo_path(p)
        };
        let with_regex = |rest: &str| -> Result<(String, Regex), String> {
            let (p, re) = rest
                .split_once(':')
                .ok_or_else(|| format!("{kind}: needs <path>:<regex>"))?;
            let re = Regex::new(re).map_err(|e| format!("verifier regex: {e}"))?;
            Ok((path(p)?, re))
        };
        match kind {
            "exists" => Ok(Verifier::Exists(path(rest)?)),
            "contains" => with_regex(rest).map(|(p, re)| Verifier::Contains(p, re)),
            "absent" => with_regex(rest).map(|(p, re)| Verifier::Absent(p, re)),
            other => Err(format!(
                "unknown verifier {other:?}: use exists:, contains: or absent:"
            )),
        }
    }

    /// The repo-relative file the check reads.
    pub fn path(&self) -> &str {
        match self {
            Verifier::Exists(p) | Verifier::Contains(p, _) | Verifier::Absent(p, _) => p,
        }
    }

    /// Whether the memory holds, given the file's contents (`None` when the
    /// file does not exist).
    pub fn holds(&self, contents: Option<&str>) -> bool {
        match (self, contents) {
            (Verifier::Exists(_), c) => c.is_some(),
            (Verifier::Contains(_, re), Some(c)) => re.is_match(c),
            (Verifier::Contains(..), None) => false,
            (Verifier::Absent(_, re), Some(c)) => !re.is_match(c),
            (Verifier::Absent(..), None) => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifiers_parse_and_check_contents() {
        let v = Verifier::parse("contains:src/db.rs:fn migrate\\(").unwrap();
        assert_eq!(v.path(), "src/db.rs");
        assert!(v.holds(Some("pub fn migrate(conn)")));
        assert!(!v.holds(Some("pub fn other()")));
        assert!(!v.holds(None));

        let v = Verifier::parse("absent:src/db.rs:unwrap\\(\\)").unwrap();
        assert!(v.holds(Some("x?")) && v.holds(None) && !v.holds(Some("x.unwrap()")));

        let v = Verifier::parse("exists:./Cargo.toml").unwrap();
        assert_eq!(v.path(), "Cargo.toml");
        assert!(v.holds(Some("")) && !v.holds(None));

        // A regex may itself contain `:`.
        let v = Verifier::parse("contains:a.rs:std::fs").unwrap();
        assert!(v.holds(Some("use std::fs;")));
    }

    #[test]
    fn bad_verifiers_are_errors() {
        for bad in [
            "exists",
            "run:cargo test",
            "contains:a.rs",
            "contains:a.rs:(",
            "exists:/etc/passwd",
            "exists:../x",
            "exists:src/*.rs",
        ] {
            assert!(Verifier::parse(bad).is_err(), "{bad}");
        }
    }
}
