//! Places (4.1): where a memory is attached, and the places a tool call
//! walks into.

use noesis_episodes::codex::patch_paths;
use noesis_episodes::evidence::{commands, PATCH_TOOL};
use serde_json::Value;

/// Where a memory is attached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// A repo-relative path, or a glob over them (`*`, `?`, `**`).
    Path(String),
    /// A command prefix, as words: `cargo test` matches `cargo test -p x`.
    Cmd(Vec<String>),
}

/// A place a tool call walked into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Walked {
    /// Repo-relative.
    Path(String),
    Command(Vec<String>),
}

impl Place {
    /// Parses `path:<path or glob>` or `cmd:<command prefix>`.
    pub fn parse(s: &str) -> Result<Place, String> {
        if let Some(p) = s.strip_prefix("path:") {
            return Ok(Place::Path(repo_path(p)?));
        }
        if let Some(c) = s.strip_prefix("cmd:") {
            let words: Vec<String> = c.split_whitespace().map(str::to_string).collect();
            if words.is_empty() {
                return Err("cmd: needs a command, e.g. `cmd:cargo test`".into());
            }
            return Ok(Place::Cmd(words));
        }
        Err(format!(
            "place {s:?} must start with `path:` or `cmd:`, e.g. `path:src/db.rs` or `cmd:cargo test`"
        ))
    }

    /// The canonical text form, as stored.
    pub fn render(&self) -> String {
        match self {
            Place::Path(p) => format!("path:{p}"),
            Place::Cmd(w) => format!("cmd:{}", w.join(" ")),
        }
    }

    pub fn is_path(&self) -> bool {
        matches!(self, Place::Path(_))
    }

    pub fn matches(&self, walked: &Walked) -> bool {
        match (self, walked) {
            (Place::Path(pattern), Walked::Path(path)) => glob_match(pattern, path),
            (Place::Cmd(prefix), Walked::Command(words)) => words.starts_with(prefix),
            _ => false,
        }
    }

    pub fn matches_any(&self, walked: &[Walked]) -> bool {
        walked.iter().any(|w| self.matches(w))
    }
}

/// A clean repo-relative path: no leading `/`, no `..`, `./` dropped.
pub fn repo_path(p: &str) -> Result<String, String> {
    let p = p.trim();
    if p.is_empty() {
        return Err("empty path".into());
    }
    if p.starts_with('/') || p.starts_with('~') {
        return Err(format!("{p:?} must be relative to the repo root"));
    }
    let parts: Vec<&str> = p
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    if parts.contains(&"..") {
        return Err(format!("{p:?} must not contain `..`"));
    }
    if parts.is_empty() {
        return Err(format!("{p:?} names the repo root, not a file"));
    }
    Ok(parts.join("/"))
}

/// The places a finished tool call walked into. `root` is the repo root and
/// `cwd` the directory the call ran in, both absolute.
pub fn walked(tool: &str, input: &Value, root: &str, cwd: &str) -> Vec<Walked> {
    let field = |k: &str| input.get(k).and_then(Value::as_str);
    let mut out = Vec::new();
    let add_path = |token: &str, out: &mut Vec<Walked>| {
        if let Some(p) = relativize(token, root, cwd) {
            let w = Walked::Path(p);
            if !out.contains(&w) {
                out.push(w);
            }
        }
    };
    match tool {
        "Bash" => {
            for words in commands(field("command").unwrap_or_default()) {
                for w in &words[1..] {
                    if looks_like_path(w) {
                        add_path(unquote(w), &mut out);
                    }
                }
                out.push(Walked::Command(words));
            }
        }
        PATCH_TOOL => {
            for p in patch_paths(field("command").unwrap_or_default()) {
                add_path(&p, &mut out);
            }
        }
        _ => {
            if let Some(p) = field("file_path").or_else(|| field("notebook_path")) {
                add_path(p, &mut out);
            }
        }
    }
    out
}

fn unquote(w: &str) -> &str {
    w.trim_matches(['\'', '"'])
}

/// A shell word that may name a file: has a `/` or `.`, is not a flag, an
/// assignment, a URL, a variable or a glob. Heuristic: a miss loses a
/// surfacing, it never surfaces a wrong one.
fn looks_like_path(w: &str) -> bool {
    let w = unquote(w);
    !w.is_empty()
        && !w.starts_with('-')
        && (w.contains('/') || w.contains('.'))
        && !w.contains("://")
        && !w.contains(['=', '$', '*', '?', '`', '<', '>', ','])
        && w != "."
        && w != ".."
}

/// `token` as a path relative to `root`, resolving it against `cwd` when it
/// is relative. `None` when it falls outside the repo.
pub fn relativize(token: &str, root: &str, cwd: &str) -> Option<String> {
    let root = root.trim_end_matches('/');
    let joined = if token.starts_with('/') {
        token.to_string()
    } else {
        format!("{}/{token}", cwd.trim_end_matches('/'))
    };
    let mut parts: Vec<&str> = Vec::new();
    for seg in joined.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    let abs = format!("/{}", parts.join("/"));
    let rel = abs.strip_prefix(root)?.strip_prefix('/')?;
    (!rel.is_empty()).then(|| rel.to_string())
}

/// Glob over `/`-separated paths: `*` and `?` stay within a segment, `**`
/// spans any number of segments (including none).
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let pat: Vec<&str> = pattern.split('/').collect();
    let segs: Vec<&str> = path.split('/').collect();
    match_segments(&pat, &segs)
}

fn match_segments(pat: &[&str], segs: &[&str]) -> bool {
    match pat.split_first() {
        None => segs.is_empty(),
        Some((&"**", rest)) => (0..=segs.len()).any(|i| match_segments(rest, &segs[i..])),
        Some((p, rest)) => match segs.split_first() {
            Some((s, srest)) => {
                match_segment(p.as_bytes(), s.as_bytes()) && match_segments(rest, srest)
            }
            None => false,
        },
    }
}

fn match_segment(p: &[u8], s: &[u8]) -> bool {
    match p.split_first() {
        None => s.is_empty(),
        Some((b'*', rest)) => (0..=s.len()).any(|i| match_segment(rest, &s[i..])),
        Some((b'?', rest)) => !s.is_empty() && match_segment(rest, &s[1..]),
        Some((c, rest)) => s.first() == Some(c) && match_segment(rest, &s[1..]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn places_parse_and_reject_what_cannot_match() {
        assert_eq!(
            Place::parse("path:./src//db.rs").unwrap(),
            Place::Path("src/db.rs".into())
        );
        assert_eq!(
            Place::parse("cmd: cargo  test ").unwrap(),
            Place::Cmd(vec!["cargo".into(), "test".into()])
        );
        for bad in [
            "src/db.rs",
            "path:/abs/db.rs",
            "path:../x",
            "path:",
            "cmd:",
            "path:.",
        ] {
            assert!(Place::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(
            Place::parse("cmd:cargo test").unwrap().render(),
            "cmd:cargo test"
        );
    }

    #[test]
    fn globs_match_within_and_across_segments() {
        assert!(glob_match("src/db.rs", "src/db.rs"));
        assert!(!glob_match("src/db.rs", "src/db.rs.bak"));
        assert!(glob_match("src/store/*.rs", "src/store/episodes.rs"));
        assert!(!glob_match("src/store/*.rs", "src/store/sub/x.rs"));
        assert!(glob_match("src/**/*.rs", "src/x.rs"));
        assert!(glob_match("src/**/*.rs", "src/a/b/x.rs"));
        assert!(glob_match("**/Cargo.toml", "Cargo.toml"));
        assert!(glob_match("migrations/00?_*.sql", "migrations/003_add.sql"));
        assert!(!glob_match("*.rs", "src/x.rs"));
    }

    #[test]
    fn paths_resolve_against_cwd_and_stay_inside_the_repo() {
        assert_eq!(
            relativize("/r/src/a.rs", "/r", "/r"),
            Some("src/a.rs".into())
        );
        assert_eq!(relativize("a.rs", "/r", "/r/src"), Some("src/a.rs".into()));
        assert_eq!(
            relativize("../lib/b.rs", "/r/", "/r/src"),
            Some("lib/b.rs".into())
        );
        assert_eq!(
            relativize("/rx/a.rs", "/r", "/r"),
            None,
            "a sibling, not inside"
        );
        assert_eq!(relativize("../../etc/hosts", "/r", "/r/src"), None);
        assert_eq!(relativize(".", "/r", "/r"), None);
    }

    #[test]
    fn tool_calls_walk_into_files_and_commands() {
        let w = walked("Read", &json!({"file_path": "/r/src/db.rs"}), "/r", "/r");
        assert_eq!(w, vec![Walked::Path("src/db.rs".into())]);

        let w = walked(
            "Bash",
            &json!({"command": "rtk sed -n 1,20p src/db.rs && cargo test -p x --manifest-path=a/Cargo.toml"}),
            "/r",
            "/r",
        );
        assert_eq!(
            w,
            vec![
                Walked::Path("src/db.rs".into()),
                Walked::Command(vec![
                    "sed".into(),
                    "-n".into(),
                    "1,20p".into(),
                    "src/db.rs".into()
                ]),
                Walked::Command(vec![
                    "cargo".into(),
                    "test".into(),
                    "-p".into(),
                    "x".into(),
                    "--manifest-path=a/Cargo.toml".into()
                ]),
            ]
        );
        assert!(Place::parse("cmd:cargo test").unwrap().matches_any(&w));
        assert!(!Place::parse("cmd:cargo build").unwrap().matches_any(&w));
        assert!(Place::parse("path:src/*.rs").unwrap().matches_any(&w));

        let patch = "*** Begin Patch\n*** Update File: src/db.rs\n@@\n-a\n+b\n*** End Patch";
        assert_eq!(
            walked("apply_patch", &json!({"command": patch}), "/r", "/r"),
            vec![Walked::Path("src/db.rs".into())]
        );
        assert!(walked(
            "Bash",
            &json!({"command": "curl https://x.io/a.json $HOME/x"}),
            "/r",
            "/r"
        )
        .iter()
        .all(|w| matches!(w, Walked::Command(_))));
    }
}
