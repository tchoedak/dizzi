//! The instructions for agents that go in the system prompt: the human's
//! own, for every repository, and the repository's, as Claude Code and
//! Codex read them. Reading is IO; expanding `@` includes is the same code
//! for both.
//!
//! - **The human's:** `<noesis home>/AGENTS.md` if it exists; otherwise
//!   Claude Code's user file, `$CLAUDE_CONFIG_DIR/CLAUDE.md` (else
//!   `~/.claude/CLAUDE.md`), so `noesis run` follows the same instructions
//!   Claude Code would in the same shell.
//! - **The repository's:** `AGENTS.md`, else `CLAUDE.md`, at its root.
//! - **Includes:** a line that is only `@<path>` is replaced by that file,
//!   up to 5 levels deep as in Claude Code. `~/` is the home directory; a
//!   relative path is from the including file's directory. Lines inside a
//!   code fence are left alone. A file that cannot be read, or an include
//!   that would loop, is named in its place, never skipped silently.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Characters of the repository's instructions put in the system prompt.
pub const MAX_REPO_CHARS: usize = 20_000;
/// Characters of the human's own instructions.
pub const MAX_USER_CHARS: usize = 40_000;
/// Include levels followed, as in Claude Code.
const MAX_DEPTH: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loaded {
    /// The file, as the system prompt and the startup line name it.
    pub name: String,
    pub text: String,
    /// Files included into it.
    pub included: usize,
    /// The full length, when it was cut to the cap.
    pub cut_from: Option<usize>,
}

/// The human's own instructions. `home` is the user's home directory and
/// `claude_dir` Claude Code's config directory.
pub fn user(noesis_home: &Path, claude_dir: &Path, home: &Path) -> Option<Loaded> {
    let path = [noesis_home.join("AGENTS.md"), claude_dir.join("CLAUDE.md")]
        .into_iter()
        .find(|p| p.is_file())?;
    let name = match path.strip_prefix(home) {
        Ok(rel) => format!("~/{}", rel.display()),
        Err(_) => path.display().to_string(),
    };
    load(&path, name, home, MAX_USER_CHARS)
}

/// The repository's instructions, at the workspace root.
pub fn repo(root: &Path, home: &Path) -> Option<Loaded> {
    let name = ["AGENTS.md", "CLAUDE.md"]
        .into_iter()
        .find(|n| root.join(n).is_file())?;
    load(&root.join(name), name.to_string(), home, MAX_REPO_CHARS)
}

fn load(path: &Path, name: String, home: &Path, max: usize) -> Option<Loaded> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut seen = HashSet::from([canonical(path)]);
    let mut included = 0;
    let mut out = expand(&text, path, home, 1, &mut seen, &mut included);
    let total = out.chars().count();
    let cut_from = (total > max).then(|| {
        out = out.chars().take(max).collect();
        out.push_str(&format!(
            "\n[cut at {max} of {total} characters; read {name} for the rest]"
        ));
        total
    });
    Some(Loaded {
        name,
        text: out,
        included,
        cut_from,
    })
}

fn canonical(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

/// Where an `@` include points, from the file that names it.
fn resolve(include: &str, from: &Path, home: &Path) -> PathBuf {
    if let Some(rest) = include.strip_prefix("~/") {
        return home.join(rest);
    }
    let p = Path::new(include);
    if p.is_absolute() {
        return p.to_path_buf();
    }
    from.parent().unwrap_or(Path::new(".")).join(p)
}

fn expand(
    text: &str,
    from: &Path,
    home: &Path,
    depth: usize,
    seen: &mut HashSet<PathBuf>,
    included: &mut usize,
) -> String {
    let mut out = String::new();
    let mut fenced = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("```") {
            fenced = !fenced;
        }
        let include = (!fenced)
            .then(|| t.strip_prefix('@'))
            .flatten()
            .filter(|p| !p.is_empty() && !p.contains(char::is_whitespace));
        match include {
            Some(inc) if depth > MAX_DEPTH => out.push_str(&format!(
                "[{inc} not included: more than {MAX_DEPTH} levels deep]"
            )),
            Some(inc) => {
                let path = resolve(inc, from, home);
                let key = canonical(&path);
                if seen.contains(&key) {
                    out.push_str(&format!("[{inc} not included again: it includes itself]"));
                } else {
                    match std::fs::read_to_string(&path) {
                        Ok(t) => {
                            seen.insert(key.clone());
                            *included += 1;
                            out.push_str(
                                expand(&t, &path, home, depth + 1, seen, included).trim_end(),
                            );
                            seen.remove(&key);
                        }
                        Err(e) => out.push_str(&format!("[{inc} could not be read: {e}]")),
                    }
                }
            }
            None => out.push_str(line),
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn noesis_home_wins_else_claude_codes_user_file_with_nested_includes() {
        let d = tempfile::tempdir().unwrap();
        let (home, noesis, claude) = (d.path(), d.path().join(".noesis"), d.path().join(".cc"));
        fs::create_dir_all(&claude).unwrap();
        fs::create_dir_all(&noesis).unwrap();
        fs::write(home.join("SOUL.md"), "be direct\n@sub/deeper.md\n").unwrap();
        fs::create_dir_all(home.join("sub")).unwrap();
        fs::write(home.join("sub/deeper.md"), "no em dashes").unwrap();
        fs::write(
            claude.join("CLAUDE.md"),
            "# Rules\n@~/SOUL.md\n```\n@not-an-include\n```\n@missing.md\n",
        )
        .unwrap();
        let u = user(&noesis, &claude, home).unwrap();
        assert_eq!(u.name, "~/.cc/CLAUDE.md");
        assert_eq!(u.included, 2);
        assert!(
            u.text.starts_with("# Rules\nbe direct\nno em dashes\n```\n@not-an-include\n```\n[missing.md could not be read:"),
            "{}",
            u.text
        );
        fs::write(noesis.join("AGENTS.md"), "noesis only").unwrap();
        let u = user(&noesis, &claude, home).unwrap();
        assert_eq!(
            (u.name.as_str(), u.text.as_str()),
            ("~/.noesis/AGENTS.md", "noesis only\n")
        );
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(user(empty.path(), empty.path(), home), None);
    }

    #[test]
    fn an_include_loop_and_depth_are_named_not_followed() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("AGENTS.md"), "top\n@a.md\n").unwrap();
        fs::write(d.path().join("a.md"), "a\n@AGENTS.md\n@b1.md").unwrap();
        for i in 1..=6 {
            fs::write(
                d.path().join(format!("b{i}.md")),
                format!("b{i}\n@b{}.md", i + 1),
            )
            .unwrap();
        }
        let r = repo(d.path(), d.path()).unwrap();
        assert!(
            r.text
                .contains("a\n[AGENTS.md not included again: it includes itself]\nb1\n"),
            "{}",
            r.text
        );
        assert!(
            r.text
                .contains("b4\n[b5.md not included: more than 5 levels deep]"),
            "{}",
            r.text
        );
    }

    #[test]
    fn long_instructions_are_cut_and_say_so() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("CLAUDE.md"), "x".repeat(MAX_REPO_CHARS + 10)).unwrap();
        let r = repo(d.path(), d.path()).unwrap();
        assert_eq!(r.cut_from, Some(MAX_REPO_CHARS + 11));
        assert!(r.text.ends_with("read CLAUDE.md for the rest]"));
    }
}
