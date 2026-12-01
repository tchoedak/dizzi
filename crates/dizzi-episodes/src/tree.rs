//! Working-tree changes, so edits count however they were made (`sed -i`,
//! `python3 -c '...write_text...'`, a codegen script), not only through
//! the host's edit tools.
//!
//! After each tool call dizzid takes a fingerprint of the repo's source
//! files that differ from the commit checked out when the turn started (its
//! base). Diffing against that fixed base, not the current `HEAD`, means a
//! `git commit` changes nothing, while a checkout or reset still does. A call that changed it is an edit; a verification that
//! itself changed files is not evidence for those changes. The IO (running
//! git, reading files) lives in dizzid; this module is the rules.

use std::collections::HashMap;

use crate::evidence::is_prose;
use crate::gate::TurnEvent;

/// Directories that only ever hold caches or installed dependencies, tracked
/// or not (a commit can sweep them in when nothing ignores them).
const CACHE_DIRS: [&str; 13] = [
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
    ".venv",
    "node_modules",
    ".next",
    ".nyc_output",
    ".gradle",
    ".cache",
    ".dizzi",
    // The same, from before the rename.
    ".noesis",
];
/// Directory names that usually hold build output but can hold source:
/// excluded only while untracked.
const BUILD_DIRS: [&str; 5] = ["target", "dist", "build", "coverage", "venv"];
/// Extensions of build or tool output, tracked or not.
const ARTIFACT_EXTENSIONS: [&str; 9] =
    ["pyc", "pyo", "o", "a", "so", "dylib", "class", "log", "tmp"];

/// One path that differs from the turn's base commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub path: String,
    pub untracked: bool,
}

/// Paths from NUL-separated git output (`git diff --name-only -z`,
/// `git ls-files -z`).
pub fn nul_paths(out: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(out)
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect()
}

/// Whether a changed path belongs in the fingerprint: never prose, caches
/// or compiled output; build directories only once tracked.
pub fn counts(c: &Change) -> bool {
    let file = c.path.rsplit('/').next().unwrap_or("");
    let dirs: Vec<&str> = c.path.split('/').collect();
    let dirs = &dirs[..dirs.len() - 1];
    let ext = file.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    let artifact = matches!(ext.as_deref(), Some(e) if ARTIFACT_EXTENSIONS.contains(&e))
        || file == ".DS_Store"
        || dirs.iter().any(|d| CACHE_DIRS.contains(d))
        || (c.untracked && dirs.iter().any(|d| BUILD_DIRS.contains(d)));
    !(artifact || is_prose(&c.path))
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
    pub tree: Option<TreeState>,
}

/// A fingerprint and the repo it was taken in. Fingerprints are only
/// compared within one repo: a session that moves between repos has not
/// edited anything by moving.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeState {
    pub root: String,
    pub fp: String,
}

/// Turn events with tree changes made explicit: a step whose fingerprint
/// differs from the previous known one changed files, so a `CodeEdit`
/// follows its own event. A verification that changed files therefore never
/// counts as evidence for them. The first fingerprint of a turn is the
/// baseline: changes before it (including the user's own between turns) are
/// not attributed to the agent.
pub fn with_tree_changes(steps: &[Step]) -> Vec<TurnEvent> {
    let mut last: HashMap<&str, &str> = HashMap::new();
    let mut out = Vec::with_capacity(steps.len());
    for s in steps {
        out.push(s.event.clone());
        if let Some(t) = &s.tree {
            let prev = last.insert(&t.root, &t.fp);
            if matches!(prev, Some(p) if p != t.fp) && s.event != TurnEvent::CodeEdit {
                out.push(TurnEvent::CodeEdit);
            }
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
    fn nul_paths_keep_spaces_and_skip_the_trailing_nul() {
        assert_eq!(
            nul_paths(b"src/a.rs\0new name.rs\0"),
            ["src/a.rs", "new name.rs"]
        );
        assert!(nul_paths(b"").is_empty());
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
        assert!(!c("target/debug/dizzi", true));
        assert!(!c("run.log", true));
        assert!(!c(".DS_Store", true));
        assert!(
            !c("__pycache__/calc.cpython-312.pyc", false),
            "committed caches still do not count"
        );
        assert!(!c("pkg/node_modules/x/index.js", false));
        assert!(c("target/notes.rs", false));
        assert!(!c("target/notes.rs", true));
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
        in_repo("/r", event, tree)
    }

    fn in_repo(root: &str, event: TurnEvent, tree: Option<&str>) -> Step {
        Step {
            event,
            tree: tree.map(|fp| TreeState {
                root: root.into(),
                fp: fp.into(),
            }),
        }
    }

    #[test]
    fn fingerprints_compare_only_within_a_repo() {
        let events = with_tree_changes(&[
            in_repo("/a", Other, Some("fa")),
            in_repo("/b", Other, Some("fb")),
            in_repo("/a", Verification { ok: true }, Some("fa")),
            in_repo("/b", Other, Some("fb2")),
        ]);
        assert_eq!(
            events,
            [Other, Other, Verification { ok: true }, Other, CodeEdit]
        );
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
