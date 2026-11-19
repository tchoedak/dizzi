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

/// The verification class of a shell line: the first check in any command,
/// else the first run, else `None`. Commands are split on `&&`, `||`, `;`,
/// `|`, `&` and newlines outside quotes; heredoc bodies are data, not
/// commands.
pub fn verification_class(command: &str) -> Option<String> {
    let body = strip_heredocs(command);
    let list = command_list(&body);
    verifying_index(&list).map(|(_, class)| class)
}

/// Each command in a shell line, as its words with assignments, wrappers and
/// subshell parens removed, split the same way as `verification_class`.
pub fn commands(command: &str) -> Vec<Vec<String>> {
    let body = strip_heredocs(command);
    command_list(&body)
        .into_iter()
        .map(|(w, _)| w.into_iter().map(str::to_string).collect())
        .collect()
}

/// Whether the shell line's exit status may belong to something other than
/// its verification command, so the status cannot say whether the check
/// passed. `cargo test | tail` exits with `tail`'s status, `cargo test; echo`
/// with `echo`'s and `cargo test || true` always succeeds. A pipe is fine
/// under `set -o pipefail` and `;` under `set -e`; `&&` passes a failure on.
pub fn exit_status_masked(command: &str) -> bool {
    let body = strip_heredocs(command);
    let list = command_list(&body);
    let Some((start, _)) = verifying_index(&list) else {
        return false;
    };
    let before = &list[..start];
    let pipefail = before.iter().any(|(w, _)| sets_option(w, "pipefail", None));
    let errexit = before
        .iter()
        .any(|(w, _)| sets_option(w, "errexit", Some('e')));
    list[start..].iter().any(|(words, sep)| match sep {
        Sep::Pipe => !pipefail && (check_class(words).is_some() || run_class(words).is_some()),
        Sep::Seq => !errexit,
        Sep::Or | Sep::Background => true,
        Sep::And | Sep::End => false,
    })
}

/// The index and class of the command that makes a line a verification:
/// the first check, else the first run.
fn verifying_index(list: &[(Vec<&str>, Sep)]) -> Option<(usize, String)> {
    list.iter()
        .enumerate()
        .find_map(|(i, (w, _))| check_class(w).map(|c| (i, c)))
        .or_else(|| {
            list.iter()
                .enumerate()
                .find_map(|(i, (w, _))| run_class(w).map(|c| (i, c)))
        })
}

/// `set -o <name>`, or a short flag group with `flag` (`set -euo pipefail`).
fn sets_option(words: &[&str], name: &str, flag: Option<char>) -> bool {
    words.first() == Some(&"set")
        && (words.contains(&name)
            || flag.is_some_and(|f| {
                words[1..]
                    .iter()
                    .any(|w| w.starts_with('-') && !w.starts_with("--") && w.contains(f))
            }))
}

/// What follows a command in a shell list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sep {
    /// `|` or `|&`.
    Pipe,
    And,
    Or,
    /// `;`, `;;` or a newline.
    Seq,
    Background,
    /// The last command.
    End,
}

/// The non-empty commands of a shell list with the separator after each.
fn command_list(body: &str) -> Vec<(Vec<&str>, Sep)> {
    let mut out: Vec<(Vec<&str>, Sep)> = split_list(body)
        .into_iter()
        .filter_map(|(seg, sep)| command_words(seg).map(|w| (w, sep)))
        .collect();
    if let Some(last) = out.last_mut() {
        last.1 = Sep::End;
    }
    out
}

/// Splits a shell list at its separators, outside quotes and `$(...)`.
/// Redirections (`2>&1`, `&>f`, `>|f`) are not separators.
fn split_list(body: &str) -> Vec<(&str, Sep)> {
    let b = body.as_bytes();
    let mut out = Vec::new();
    let (mut start, mut i) = (0, 0);
    let (mut single, mut double, mut backtick) = (false, false, false);
    let mut subst = 0usize;
    while i < b.len() {
        let c = b[i];
        if single {
            single = c != b'\'';
            i += 1;
            continue;
        }
        if c == b'\\' {
            i += 2;
            continue;
        }
        if double || backtick {
            if (double && c == b'"') || (backtick && c == b'`') {
                (double, backtick) = (false, false);
            }
            i += 1;
            continue;
        }
        let next = b.get(i + 1).copied();
        let prev = i.checked_sub(1).map(|p| b[p]);
        let sep = match c {
            b'\'' => {
                single = true;
                None
            }
            b'"' => {
                double = true;
                None
            }
            b'`' => {
                backtick = true;
                None
            }
            b'$' if next == Some(b'(') => {
                subst += 1;
                i += 2;
                continue;
            }
            b'(' if subst > 0 => {
                subst += 1;
                None
            }
            b')' if subst > 0 => {
                subst -= 1;
                None
            }
            _ if subst > 0 => None,
            b'|' if prev == Some(b'>') => None,
            b'|' if next == Some(b'|') => Some((Sep::Or, 2)),
            b'|' if next == Some(b'&') => Some((Sep::Pipe, 2)),
            b'|' => Some((Sep::Pipe, 1)),
            b'&' if next == Some(b'&') => Some((Sep::And, 2)),
            b'&' if next == Some(b'>') || matches!(prev, Some(b'>' | b'<')) => None,
            b'&' => Some((Sep::Background, 1)),
            b';' if next == Some(b';') => Some((Sep::Seq, 2)),
            b';' | b'\n' => Some((Sep::Seq, 1)),
            _ => None,
        };
        if let Some((sep, len)) = sep {
            out.push((&body[start..i], sep));
            start = i + len;
            i += len;
        } else {
            i += 1;
        }
    }
    out.push((&body[start.min(b.len())..], Sep::End));
    out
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
    // Closing parens are trimmed last: `drop_assignments` counts them.
    let mut words: Vec<&str> = segment
        .split_whitespace()
        .map(|w| w.trim_start_matches('('))
        .filter(|w| !w.is_empty())
        .collect();
    // Leading `VAR=value` assignments are not the command.
    drop_assignments(&mut words);
    loop {
        let before = words.len();
        for wrapper in WRAPPERS {
            if words.len() > wrapper.len() && words[..wrapper.len()] == *wrapper {
                words.drain(..wrapper.len());
            }
        }
        drop_assignments(&mut words);
        if words.len() == before {
            break;
        }
    }
    let words: Vec<&str> = words
        .into_iter()
        .map(|w| w.trim_end_matches(')'))
        .filter(|w| !w.is_empty())
        .collect();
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

/// Removes leading `VAR=value` words, including a `$(...)` value that
/// whitespace split into several words.
fn drop_assignments(words: &mut Vec<&str>) {
    while words.first().is_some_and(|w| is_assignment(w)) {
        let mut depth = parens(words.remove(0));
        while depth > 0 && !words.is_empty() {
            depth += parens(words.remove(0));
        }
    }
}

/// Open minus closed parentheses in a word.
fn parens(word: &str) -> i32 {
    word.chars()
        .map(|c| match c {
            '(' => 1,
            ')' => -1,
            _ => 0,
        })
        .sum()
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
    fn separators_inside_quotes_substitutions_and_redirections_do_not_split() {
        assert_eq!(
            commands("cargo test 2>&1 | grep -E 'ok|FAILED' &>/dev/null"),
            vec![
                vec!["cargo", "test", "2>&1"],
                vec!["grep", "-E", "'ok|FAILED'", "&>/dev/null"],
            ]
        );
        assert_eq!(
            commands("f=$(ls | head -1); echo \"a;b\" >| out"),
            vec![vec!["echo", "\"a;b\"", ">|", "out"]]
        );
    }

    #[test]
    fn exit_status_is_masked_when_something_after_the_check_sets_it() {
        for cmd in [
            "cargo test 2>&1 | tail -20",
            "cd r && cargo test --workspace 2>&1 | grep -E '^test result|FAILED'",
            "cargo test |& tee log",
            "cargo clippy -- -D warnings 2>&1 | head -5 && cargo test",
            "cargo test; echo exit=$?",
            "pytest -q || true",
            "cargo test && echo ok || echo bad",
            "cargo test\ngit status",
            "./install.sh 2>&1 | grep done",
            "set -e; cargo test | tail",
            "set -o pipefail; cargo test; echo done",
        ] {
            assert!(exit_status_masked(cmd), "{cmd}");
        }
    }

    #[test]
    fn exit_status_is_the_checks_own_otherwise() {
        for cmd in [
            "cargo test",
            "cd r && cargo test 2>&1",
            "cargo fmt --check && cargo clippy && cargo test",
            "cargo build && git log | head -3",
            "git diff | head; cargo test",
            "set -o pipefail; cargo test 2>&1 | tail -20",
            "set -euo pipefail\ncargo test | tail\ncargo clippy",
            "set -e; cargo test; cargo clippy",
            "cargo test 2>&1\n",
            "python3 - <<'EOF'\nprint(1) | x; y\nEOF\npytest -q",
            "echo 'a | b'; ls",
            "ls | grep x; git status",
        ] {
            assert!(!exit_status_masked(cmd), "{cmd}");
        }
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
            ("X=$(pwd) cargo test", "cargo test"),
            ("V=$(git rev-parse --short HEAD) pytest -q", "pytest"),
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
