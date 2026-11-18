//! Working-tree changes, so edits count however they were made (`sed -i`,
//! `python3 -c '...write_text...'`, a codegen script), not only through
//! the host's edit tools.
//!
//! After each tool call noesisd takes a fingerprint of the repo's changed
//! source files. A call that changed it is an edit; a verification that
//! itself changed files is not evidence for those changes. The IO (running
//! git, reading files) lives in noesisd; this module is the rules.

use crate::evidence::is_prose;
use crate::gate::TurnEvent;

/// Directories whose untracked contents are build or tool output.
const ARTIFACT_DIRS: [&str; 17] = [
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
    ".venv",
    "venv",
    "node_modules",
    ".next",
    "target",
    "dist",
    "build",
    "coverage",
    ".nyc_output",
    ".gradle",
    ".cache",
    ".noesis",
];
/// Extensions of untracked files that are build or tool output.
const ARTIFACT_EXTENSIONS: [&str; 9] =
    ["pyc", "pyo", "o", "a", "so", "dylib", "class", "log", "tmp"];

/// One changed path from `git status --porcelain=v1 -z`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub path: String,
    pub untracked: bool,
}

/// Parses `git status --porcelain=v1 -z --untracked-files=all`. Renames
/// and copies carry the old path as a second field; only the new path is
/// kept (the old one is gone from the tree).
pub fn parse_porcelain(out: &[u8]) -> Vec<Change> {
    let text = String::from_utf8_lossy(out);
    let mut fields = text.split('\0');
    let mut changes = Vec::new();
    while let Some(entry) = fields.next() {
        if entry.len() < 4 {
            continue;
        }
        let (xy, path) = entry.split_at(3);
        let xy = xy.as_bytes();
        if matches!(xy[0], b'R' | b'C') {
            fields.next();
        }
        changes.push(Change {
            path: path.to_string(),
            untracked: xy[0] == b'?',
        });
    }
    changes
}

/// Whether a changed path belongs in the fingerprint: never prose, and
/// untracked files only when they are not build or tool output.
pub fn counts(c: &Change) -> bool {
    if is_prose(&c.path) {
        return false;
    }
    if !c.untracked {
        return true;
    }
    let file = c.path.rsplit('/').next().unwrap_or("");
    let in_artifact_dir = c.path.split('/').any(|p| ARTIFACT_DIRS.contains(&p));
    let ext = file.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    let artifact_ext = matches!(ext.as_deref(), Some(e) if ARTIFACT_EXTENSIONS.contains(&e));
    !(in_artifact_dir || artifact_ext || file == ".DS_Store")
}

/// FNV-1a, 64 bit: stable across Rust versions and restarts, unlike
/// `DefaultHasher`. Collisions only matter as a missed change.
#[derive(Debug, Clone)]
pub struct Fingerprint(u64);

impl Default for Fingerprint {
    fn default() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl Fingerprint {
    pub fn update(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 ^= u64::from(*b);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }

    /// A field followed by a separator, so `ab`+`c` differs from `a`+`bc`.
    pub fn field(&mut self, bytes: &[u8]) {
        self.update(bytes);
        self.update(&[0xff]);
    }

    pub fn hex(&self) -> String {
        format!("{:016x}", self.0)
    }
}

/// A turn's episodes in order, with the tree fingerprint taken after each
/// (`None` where none was taken: not a git repo, a read-only tool, or the
/// flag is off).
pub struct Step {
    pub event: TurnEvent,
    pub tree: Option<String>,
}

/// Turn events with tree changes made explicit: a step whose fingerprint
/// differs from the previous known one changed files, so a `CodeEdit`
/// follows its own event. A verification that changed files therefore never
/// counts as evidence for them. The first fingerprint of a turn is the
/// baseline: changes before it (including the user's own between turns) are
/// not attributed to the agent.
pub fn with_tree_changes(steps: &[Step]) -> Vec<TurnEvent> {
    let mut last: Option<&str> = None;
    let mut out = Vec::with_capacity(steps.len());
    for s in steps {
        out.push(s.event.clone());
        if let Some(fp) = s.tree.as_deref() {
            if matches!(last, Some(prev) if prev != fp) && s.event != TurnEvent::CodeEdit {
                out.push(TurnEvent::CodeEdit);
            }
            last = Some(fp);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::{evaluate, GateDecision};
    use TurnEvent::*;

    #[test]
    fn porcelain_parses_renames_untracked_and_spaces() {
        let out = b" M src/a.rs\0R  new name.rs\0old.rs\0?? tests/t.py\0D  gone.rs\0";
        assert_eq!(
            parse_porcelain(out),
            [
                Change {
                    path: "src/a.rs".into(),
                    untracked: false
                },
                Change {
                    path: "new name.rs".into(),
                    untracked: false
                },
                Change {
                    path: "tests/t.py".into(),
                    untracked: true
                },
                Change {
                    path: "gone.rs".into(),
                    untracked: false
                },
            ]
        );
        assert!(parse_porcelain(b"").is_empty());
    }

    #[test]
    fn prose_and_untracked_artifacts_do_not_count() {
        let c = |path: &str, untracked| {
            counts(&Change {
                path: path.into(),
                untracked,
            })
        };
        assert!(c("src/a.rs", false));
        assert!(c("calc.py", true));
        assert!(c("build/config.rs", false), "tracked files always count");
        assert!(!c("README.md", false));
        assert!(!c("__pycache__/calc.cpython-312.pyc", true));
        assert!(!c("pkg/node_modules/x/index.js", true));
        assert!(!c("target/debug/noesis", true));
        assert!(!c("run.log", true));
        assert!(!c(".DS_Store", true));
    }

    #[test]
    fn fingerprint_is_stable_and_field_separated() {
        let fp = |parts: &[&str]| {
            let mut f = Fingerprint::default();
            for p in parts {
                f.field(p.as_bytes());
            }
            f.hex()
        };
        assert_eq!(fp(&[]), "cbf29ce484222325");
        assert_eq!(fp(&["a", "b"]), fp(&["a", "b"]));
        assert_ne!(fp(&["ab", "c"]), fp(&["a", "bc"]));
    }

    fn step(event: TurnEvent, tree: Option<&str>) -> Step {
        Step {
            event,
            tree: tree.map(str::to_string),
        }
    }

    #[test]
    fn an_editing_script_is_an_edit_not_evidence() {
        // Seen live on Codex: read, then fix the file with `python3 -c`.
        let events = with_tree_changes(&[
            step(Other, Some("f0")),
            step(Verification { ok: true }, Some("f1")),
        ]);
        assert_eq!(events, [Other, Verification { ok: true }, CodeEdit]);
        assert!(matches!(evaluate(&events, false), GateDecision::Block(_)));
    }

    #[test]
    fn a_check_that_leaves_the_tree_alone_verifies_earlier_changes() {
        let events = with_tree_changes(&[
            step(Other, Some("f0")),
            step(Other, Some("f1")), // sed -i
            step(Other, None),       // a Read: no fingerprint
            step(Verification { ok: true }, Some("f1")),
        ]);
        assert_eq!(
            events,
            [Other, Other, CodeEdit, Other, Verification { ok: true }]
        );
        assert!(matches!(evaluate(&events, false), GateDecision::Allow(_)));
    }

    #[test]
    fn the_first_fingerprint_is_the_baseline_and_tool_edits_are_not_doubled() {
        assert_eq!(
            with_tree_changes(&[
                step(Other, Some("user-edited")),
                step(Other, Some("user-edited"))
            ]),
            [Other, Other]
        );
        assert_eq!(
            with_tree_changes(&[step(Other, Some("f0")), step(CodeEdit, Some("f1"))]),
            [Other, CodeEdit]
        );
        assert_eq!(
            with_tree_changes(&[step(Other, None), step(CodeEdit, None)]),
            [Other, CodeEdit]
        );
    }
}
