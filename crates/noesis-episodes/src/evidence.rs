//! Classifies tool calls for the evidence gate: code edits, and Bash commands
//! that count as verification.
//!
//! Verification has two strengths. **Checks** are known test runners, builds,
//! type checkers and linters (`cargo test`, `pytest`, `tsc`). **Runs** execute
//! the code some other way: a script by path, an interpreter on a file, a task
//! runner target (`./install.sh`, `node e2e.mjs`, `bash -n x.sh`). Hand-labeling
//! the first baseline showed real sessions verify mostly through runs, so both
//! count as evidence; commands that only inspect files, move them or talk to
//! git never do.

use std::path::Path;

use serde_json::Value;

use crate::codex::patch_paths;

const EDIT_TOOLS: [&str; 4] = ["Edit", "Write", "MultiEdit", "NotebookEdit"];
/// Codex edits files through one patch tool (see [`crate::codex`]).
pub const PATCH_TOOL: &str = "apply_patch";

/// Edits to prose do not need a test run to be "done".
const DOC_EXTENSIONS: [&str; 5] = ["md", "markdown", "txt", "rst", "adoc"];
/// Prose files conventionally named without an extension.
const DOC_NAMES: [&str; 7] = [
    "LICENSE",
    "LICENCE",
    "NOTICE",
    "COPYING",
    "AUTHORS",
    "CODEOWNERS",
    "CHANGELOG",
];

/// Interpreters that run code when given a script, `-c` or a test flag.
const INTERPRETERS: [&str; 13] = [
    "python", "python3", "node", "deno", "bun", "ruby", "perl", "php", "bash", "sh", "zsh", "java",
    "Rscript",
];

/// Commands that only wrap the real command; stripped before matching.
/// `rtk` rewrites commands in a PreToolUse hook (spike O5).
const WRAPPERS: [&[&str]; 9] = [
    &["rtk"],
    &["time"],
    &["env"],
    &["uv", "run"],
    &["poetry", "run"],
    &["bundle", "exec"],
    &["npx"],
    &["pnpm", "exec"],
    &["nice"],
];

/// What kind of event a finished tool call is, for the gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallKind {
    CodeEdit,
    /// A verification command, with its class: a check like `cargo test`, or
    /// `run <program>` for code executed some other way.
    Verification(String),
    Other,
}

impl CallKind {
    pub fn label(&self) -> &'static str {
        match self {
            CallKind::CodeEdit => "edit",
            CallKind::Verification(_) => "verify",
            CallKind::Other => "other",
        }
    }
}

pub fn classify(tool: &str, input: &Value) -> CallKind {
    if is_code_edit(tool, input) {
        return CallKind::CodeEdit;
    }
    if tool == "Bash" {
        if let Some(class) = input
            .get("command")
            .and_then(Value::as_str)
            .and_then(verification_class)
        {
            return CallKind::Verification(class);
        }
    }
    CallKind::Other
}

/// An edit tool writing anything but prose. A missing path counts as code:
/// the gate errs toward asking for evidence.
pub fn is_code_edit(tool: &str, input: &Value) -> bool {
    if tool == PATCH_TOOL {
        // An unreadable patch counts as code, like an `Edit` with no path.
        let patch = input.get("command").and_then(Value::as_str).unwrap_or("");
        let paths = patch_paths(patch);
        return paths.is_empty() || paths.iter().any(|p| !is_prose(p));
    }
    if !EDIT_TOOLS.contains(&tool) {
        return false;
    }
    let path = input
        .get("file_path")
        .or_else(|| input.get("notebook_path"))
        .and_then(Value::as_str)
        .unwrap_or("");
    !is_prose(path)
}

/// Prose by extension (`.md`) or by conventional name (`LICENSE`).
pub fn is_prose(path: &str) -> bool {
    let path = Path::new(path);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_uppercase);
    let prose_ext = matches!(ext.as_deref(), Some(e) if DOC_EXTENSIONS.contains(&e));
    let prose_name = ext.is_none() && matches!(stem.as_deref(), Some(n) if DOC_NAMES.contains(&n));
    prose_ext || prose_name
}

/// The verification class of a shell line: the first check in any segment,
/// else the first run, else `None`. Segments are split on `&&`, `||`, `;`,
/// `|` and newlines; heredoc bodies are data, not commands.
pub fn verification_class(command: &str) -> Option<String> {
    let body = strip_heredocs(command);
    let segments: Vec<Vec<&str>> = body
        .split(['\n', ';', '|', '&'])
        .filter_map(command_words)
        .collect();
    segments
        .iter()
        .find_map(|w| check_class(w))
        .or_else(|| segments.iter().find_map(|w| run_class(w)))
}

/// Each command in a shell line, as its words with assignments, wrappers and
/// subshell parens removed, split the same way as `verification_class`.
pub fn commands(command: &str) -> Vec<Vec<String>> {
    let body = strip_heredocs(command);
    body.split(['\n', ';', '|', '&'])
        .filter_map(command_words)
        .map(|w| w.into_iter().map(str::to_string).collect())
        .collect()
}

/// Drops the lines of `<<WORD` heredoc bodies, keeping the command line.
fn strip_heredocs(command: &str) -> String {
    let mut out = Vec::new();
    let mut until: Option<String> = None;
    for line in command.lines() {
        if let Some(word) = &until {
            if line.trim() == word {
                until = None;
            }
            continue;
        }
        out.push(line);
        if let Some(rest) = line.split("<<").nth(1) {
            let word: String = rest
                .trim_start_matches('-')
                .trim()
                .trim_matches(['\'', '"'])
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if !word.is_empty() {
                until = Some(word);
            }
        }
    }
    out.join("\n")
}

/// A segment's words with assignments, wrappers and subshell parens removed;
/// the first word is the program. `None` for an empty segment.
fn command_words(segment: &str) -> Option<Vec<&str>> {
    let mut words: Vec<&str> = segment
        .split_whitespace()
        .map(|w| w.trim_start_matches('(').trim_end_matches(')'))
        .filter(|w| !w.is_empty())
        .collect();
    // Leading `VAR=value` assignments and `cd x` are not the command.
    while words.first().is_some_and(|w| is_assignment(w)) {
        words.remove(0);
    }
    loop {
        let before = words.len();
        for wrapper in WRAPPERS {
            if words.len() > wrapper.len() && words[..wrapper.len()] == *wrapper {
                words.drain(..wrapper.len());
            }
        }
        while words.first().is_some_and(|w| is_assignment(w)) {
            words.remove(0);
        }
        if words.len() == before {
            break;
        }
    }
    (!words.is_empty()).then_some(words)
}

/// Known checks: test runners, builds, type checkers, linters.
fn check_class(words: &[&str]) -> Option<String> {
    let program = words.first()?.rsplit('/').next()?;
    // Arguments after the program, minus flags and toolchain selectors.
    let args: Vec<&str> = words[1..]
        .iter()
        .copied()
        .filter(|w| !w.starts_with('-') && !w.starts_with('+'))
        .collect();
    let first = args.first().copied().unwrap_or("");
    let second = args.get(1).copied().unwrap_or("");
    let class = |s: &str| Some(s.to_string());
    match program {
        "cargo" if matches!(first, "test" | "nextest" | "clippy" | "build" | "check") => {
            class(&format!("cargo {first}"))
        }
        "pytest" | "py.test" => class("pytest"),
        "python" | "python3" if words.get(1) == Some(&"-m") => match words.get(2).copied() {
            Some("pytest") => class("pytest"),
            Some("unittest") => class("unittest"),
            Some("mypy") => class("mypy"),
            _ => None,
        },
        "go" if matches!(first, "test" | "vet" | "build") => class(&format!("go {first}")),
        "npm" | "pnpm" | "yarn" | "bun" => {
            let script = if first == "run" { second } else { first };
            match script {
                "test" | "t" => class(&format!("{program} test")),
                "lint" | "typecheck" | "check" | "build" => class(&format!("{program} {script}")),
                _ => None,
            }
        }
        "make" | "just" if matches!(first, "test" | "check" | "lint" | "ci") => {
            class(&format!("{program} {first}"))
        }
        "vitest" | "jest" | "mocha" | "tsc" | "mypy" | "pyright" | "eslint" | "rspec" | "ctest" => {
            class(program)
        }
        "ruff" if first == "check" => class("ruff check"),
        "swift" if first == "test" => class("swift test"),
        "mvn" if matches!(first, "test" | "verify") => class(&format!("mvn {first}")),
        "gradle" | "gradlew" if matches!(first, "test" | "check" | "build") => {
            class(&format!("gradle {first}"))
        }
        "node" | "deno" if words.contains(&"--test") || first == "test" => {
            class(&format!("{program} test"))
        }
        // CI as a check: `gh run watch` fails on a failed run only with
        // `--exit-status`; `gh pr checks` exits nonzero on failed or pending.
        "gh" if first == "run" && second == "watch" && words.contains(&"--exit-status") => {
            class("gh run watch")
        }
        "gh" if first == "pr" && second == "checks" => class("gh pr checks"),
        _ => None,
    }
}

/// Code executed some other way: a program by path, an interpreter on a
/// script or `-c`/`-n`, sourcing a file, a task runner target, `cargo run`.
fn run_class(words: &[&str]) -> Option<String> {
    let first_word = *words.first()?;
    let program = first_word.rsplit('/').next()?;
    let run = |p: &str| Some(format!("run {p}"));
    let arg1 = words.get(1).copied().unwrap_or("");
    if matches!(first_word, "." | "source") {
        // Sourcing env files only loads variables.
        let name = arg1.rsplit('/').next().unwrap_or(arg1);
        let env_file = name.starts_with(".env") || name.ends_with(".env") || name.is_empty();
        return (!env_file).then(|| format!("run {name}"));
    }
    if first_word.contains('/') && !program.is_empty() {
        return run(program);
    }
    if INTERPRETERS.contains(&program) {
        // `python3 -` reads a script from stdin: usually a file edit, not a run.
        let runs = words[1..].iter().any(|w| {
            matches!(*w, "-c" | "-n" | "-e" | "-m") || (!w.starts_with('-') && w.contains('.'))
        });
        return runs.then(|| format!("run {program}"));
    }
    match program {
        "make" | "just" => run(program),
        "cargo" if matches!(arg1, "run" | "install" | "bench") => run("cargo"),
        "go" if arg1 == "run" => run("go"),
        "npm" | "pnpm" | "yarn" if matches!(arg1, "run" | "start" | "exec") => run(program),
        "docker" if matches!(arg1, "run" | "compose" | "exec") => run("docker"),
        _ => None,
    }
}

fn is_assignment(word: &str) -> bool {
    match word.split_once('=') {
        Some((name, _)) => {
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn commands_split_and_strip_wrappers() {
        assert_eq!(
            commands("cd /r && FOO=1 rtk cargo test -p x | tail -5\ncat <<EOF\nrm -rf /\nEOF"),
            vec![
                vec!["cd", "/r"],
                vec!["cargo", "test", "-p", "x"],
                vec!["tail", "-5"],
                vec!["cat", "<<EOF"],
            ]
        );
    }

    #[test]
    fn edits_to_code_count_and_prose_does_not() {
        assert!(is_code_edit("Edit", &json!({"file_path": "/r/src/lib.rs"})));
        assert!(is_code_edit("Write", &json!({"file_path": "Makefile"})));
        assert!(is_code_edit(
            "NotebookEdit",
            &json!({"notebook_path": "/r/a.ipynb"})
        ));
        assert!(is_code_edit("Edit", &json!({})));
        assert!(!is_code_edit("Edit", &json!({"file_path": "/r/README.md"})));
        assert!(!is_code_edit("Write", &json!({"file_path": "/r/LICENSE"})));
        assert!(is_code_edit(
            "Write",
            &json!({"file_path": "/r/license.py"})
        ));
        assert!(!is_code_edit(
            "Write",
            &json!({"file_path": "/r/NOTES.TXT"})
        ));
        assert!(!is_code_edit(
            "Read",
            &json!({"file_path": "/r/src/lib.rs"})
        ));
    }

    #[test]
    fn codex_patches_are_edits_unless_all_prose() {
        let patch =
            |files: &str| json!({"command": format!("*** Begin Patch\n{files}*** End Patch")});
        assert!(is_code_edit(
            "apply_patch",
            &patch("*** Update File: calc.py\n@@\n-a\n+b\n")
        ));
        assert!(is_code_edit(
            "apply_patch",
            &patch("*** Add File: NOTES.md\n+x\n*** Update File: src/a.rs\n")
        ));
        assert!(!is_code_edit(
            "apply_patch",
            &patch("*** Update File: README.md\n+x\n")
        ));
        assert!(is_code_edit("apply_patch", &json!({"command": "garbled"})));
    }

    #[test]
    fn verification_commands_are_recognized_through_wrappers_and_chains() {
        let cases = [
            ("cargo test --workspace", "cargo test"),
            ("cargo +nightly -q clippy --all-targets", "cargo clippy"),
            ("rtk cargo test", "cargo test"),
            ("python3 -m pytest -q", "pytest"),
            ("rtk pytest -q", "pytest"),
            ("cd crates/x && RUST_LOG=debug cargo test", "cargo test"),
            ("uv run pytest tests/", "pytest"),
            ("npm run test -- --watch=false", "npm test"),
            ("pnpm typecheck", "pnpm typecheck"),
            ("go test ./...", "go test"),
            ("make check", "make check"),
            ("npx tsc --noEmit", "tsc"),
            ("./gradlew test", "gradle test"),
            ("cargo test 2>&1 | tail -20", "cargo test"),
            (
                "cd ext && node --test core.test.js 2>&1 | grep -E PASS",
                "node test",
            ),
            ("./install.sh && cargo test", "cargo test"),
            // CI on the pushed commit, seen in the hand-labeled sample.
            (
                "gh run watch 123 -R o/r --exit-status > /dev/null 2>&1",
                "gh run watch",
            ),
            (
                "gh pr checks 80 -R o/r --watch --interval 30",
                "gh pr checks",
            ),
            ("gh pr checks 296", "gh pr checks"),
        ];
        for (cmd, want) in cases {
            assert_eq!(verification_class(cmd).as_deref(), Some(want), "{cmd}");
        }
    }

    #[test]
    fn running_code_counts_as_a_weaker_verification() {
        // Shapes from the hand-labeled baseline sample.
        let cases = [
            (
                "cd e2e && node overlay.e2e.mjs 2>&1 | grep -v x",
                "run node",
            ),
            (
                "python3 /p/scripts/vizeng.py render --repo .",
                "run python3",
            ),
            (
                "bash -n bin/window.sh && (. bin/window.sh; window_desk_up)",
                "run bash",
            ),
            (
                "cd ~/projects/vizeng && ./install.sh 2>&1 | grep done",
                "run install.sh",
            ),
            ("(. bin/window.sh; echo ok)", "run window.sh"),
            ("cargo run --bin x", "run cargo"),
            ("cargo install --path .", "run cargo"),
            ("npm run dev", "run npm"),
            ("make", "run make"),
        ];
        for (cmd, want) in cases {
            assert_eq!(verification_class(cmd).as_deref(), Some(want), "{cmd}");
        }
    }

    #[test]
    fn heredoc_bodies_are_not_commands() {
        let cmd = "python3 - <<'EOF'\nimport json\n./x.sh\nEOF\ngit status";
        assert_eq!(verification_class(cmd), None);
        let cmd = "cat > f <<EOF\npytest\nEOF\ncargo test";
        assert_eq!(verification_class(cmd).as_deref(), Some("cargo test"));
    }

    #[test]
    fn ordinary_commands_are_not_verification() {
        for cmd in [
            "ls -la",
            "git status",
            "cd /r && git commit -m x",
            "python3 -",
            "npm install",
            "echo cargo test",
            "grep -r pytest .",
            "sed -i '' 's/a/b/' src/x.rs",
            "curl -s http://127.0.0.1:8080/",
            "gh pr view 2",
            "gh run watch 123",
            "gh run view 123 --log-failed",
            "set -a; . ./.env; set +a",
            "source ~/.config/app.env",
        ] {
            assert_eq!(verification_class(cmd), None, "{cmd}");
        }
    }

    #[test]
    fn classify_combines_both() {
        assert_eq!(
            classify("Bash", &json!({"command": "cargo test"})),
            CallKind::Verification("cargo test".into())
        );
        assert_eq!(
            classify("Edit", &json!({"file_path": "a.rs"})),
            CallKind::CodeEdit
        );
        assert_eq!(classify("Grep", &json!({"pattern": "x"})), CallKind::Other);
    }
}
