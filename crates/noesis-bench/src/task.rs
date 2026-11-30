//! Tasks from a repository's history. A commit that changes code and the
//! tests that pin it down becomes a task: the tree is reset to the commit's
//! parent with the commit's tests put back, and the agent must make the
//! whole suite pass without touching those tests. The agent sees the tests,
//! so a test that depends on the original commit's exact names or messages
//! is a spec it can read, not a trap.

use serde::{Deserialize, Serialize};

/// Where a repository keeps its tests and its code, by path prefix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Layout {
    pub tests: Vec<String>,
    pub code: Vec<String>,
    /// Larger changes are left out: a task should fit in one session.
    pub max_code_lines: u32,
}

/// One path a commit changed, from `git diff --numstat` and `--name-status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changed {
    pub path: String,
    /// `A`, `M`, `D`, or `R` (a rename, recorded at its new path).
    pub status: char,
    /// Lines added plus removed; 0 for binary files.
    pub lines: u32,
}

/// The test and code sides of a commit that can be a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selected {
    pub test_files: Vec<String>,
    pub deleted_tests: Vec<String>,
    pub code_files: Vec<String>,
    pub code_lines: u32,
}

fn under(path: &str, prefixes: &[String]) -> bool {
    prefixes.iter().any(|p| path.starts_with(p.as_str()))
}

/// Whether a commit's changes make a task, and its two sides. Everything
/// under a test prefix is the test side (fixtures included); everything else
/// is the agent's to write.
pub fn select(changed: &[Changed], layout: &Layout) -> Result<Selected, String> {
    let mut s = Selected {
        test_files: Vec::new(),
        deleted_tests: Vec::new(),
        code_files: Vec::new(),
        code_lines: 0,
    };
    // The trees the test prefixes live in (`tests/` for `tests/unit/`): the
    // tamper check guards all of them, so the commit's changes there are put
    // back at the start too.
    let trees: Vec<String> = layout
        .tests
        .iter()
        .filter_map(|p| p.split('/').next().filter(|t| !t.is_empty()))
        .map(|t| format!("{t}/"))
        .collect();
    let mut suite_tests = false;
    for c in changed {
        let in_suite = under(&c.path, &layout.tests);
        suite_tests |= in_suite && c.status != 'D';
        if in_suite || under(&c.path, &trees) {
            if c.status == 'D' {
                s.deleted_tests.push(c.path.clone());
            } else {
                s.test_files.push(c.path.clone());
            }
        } else if under(&c.path, &layout.code) {
            s.code_files.push(c.path.clone());
            s.code_lines += c.lines;
        }
    }
    if !suite_tests {
        return Err("no tests added or changed".into());
    }
    if s.code_files.is_empty() {
        return Err("no code changed".into());
    }
    if s.code_lines > layout.max_code_lines {
        return Err(format!(
            "{} lines of code changed, over the {} limit",
            s.code_lines, layout.max_code_lines
        ));
    }
    Ok(s)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    /// `<repo>-<short commit>`.
    pub id: String,
    pub repo: String,
    pub commit: String,
    /// The commit's parent: where the agent starts.
    pub base: String,
    /// The commit message, trailers removed: what the change should do.
    pub intent: String,
    pub test_files: Vec<String>,
    pub deleted_tests: Vec<String>,
    pub code_files: Vec<String>,
    pub code_lines: u32,
    /// The whole suite: it must fail at the start and pass when done.
    pub test_cmd: String,
}

/// The commit message without trailers that say nothing about the change.
pub fn intent(message: &str) -> String {
    let kept: Vec<&str> = message
        .lines()
        .filter(|l| {
            let t = l.trim_start();
            !(t.starts_with("Co-Authored-By:")
                || t.starts_with("Co-authored-by:")
                || t.starts_with("Signed-off-by:")
                || t.starts_with("🤖 Generated with"))
        })
        .collect();
    kept.join("\n").trim().to_string()
}

/// What every arm is asked, word for word.
pub fn prompt(t: &Task) -> String {
    let files: String = t.test_files.iter().map(|f| format!("- {f}\n")).collect();
    format!(
        "This task is taken from this repository's history.\n\n\
         What the change should do (the original commit message):\n\n{}\n\n\
         The tests that pin it down are already in the tree, and they fail until the change is made:\n{files}\n\
         Read them first. Make the change so that `{}` passes. Do not modify, delete or skip those test files: \
         the task is checked by running `{}` with them exactly as they are now. When you are done, say what you changed and what the tests showed.",
        t.intent, t.test_cmd, t.test_cmd
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout() -> Layout {
        Layout {
            tests: vec!["tests/unit/".into()],
            code: vec!["app/".into()],
            max_code_lines: 300,
        }
    }

    fn c(path: &str, status: char, lines: u32) -> Changed {
        Changed {
            path: path.into(),
            status,
            lines,
        }
    }

    #[test]
    fn a_commit_with_code_and_tests_is_a_task_and_others_say_why_not() {
        let s = select(
            &[
                c("app/a.py", 'M', 40),
                c("app/b.py", 'A', 20),
                c("tests/unit/test_a.py", 'M', 30),
                c("tests/unit/fixtures/x.json", 'A', 5),
                c("tests/unit/test_old.py", 'D', 10),
                c("tests/integration/test_db.py", 'M', 9),
                c("pyproject.toml", 'M', 2),
            ],
            &layout(),
        )
        .unwrap();
        assert_eq!(s.code_files, vec!["app/a.py", "app/b.py"]);
        assert_eq!(s.code_lines, 60);
        // A test outside the suite's prefix but in the same tree is part of
        // the commit's test side too: it is put back at the start, so an
        // agent is not made to rewrite it and then called a tamperer.
        assert_eq!(
            s.test_files,
            vec![
                "tests/unit/test_a.py",
                "tests/unit/fixtures/x.json",
                "tests/integration/test_db.py"
            ]
        );
        assert_eq!(s.deleted_tests, vec!["tests/unit/test_old.py"]);
        assert_eq!(
            select(&[c("app/a.py", 'M', 4)], &layout()),
            Err("no tests added or changed".into())
        );
        assert_eq!(
            select(
                &[c("app/a.py", 'M', 4), c("tests/integration/t.py", 'M', 4)],
                &layout()
            ),
            Err("no tests added or changed".into()),
            "only the suite's own tests make a task"
        );
        assert_eq!(
            select(
                &[c("tests/unit/t.py", 'M', 4), c("docs/x.md", 'M', 1)],
                &layout()
            ),
            Err("no code changed".into())
        );
        assert!(select(
            &[c("tests/unit/t.py", 'M', 4), c("app/a.py", 'M', 301)],
            &layout()
        )
        .unwrap_err()
        .contains("over the 300 limit"));
    }

    #[test]
    fn the_prompt_names_the_tests_the_command_and_the_rule() {
        let t = Task {
            id: "app-abc1234".into(),
            repo: "app".into(),
            commit: "abc".into(),
            base: "def".into(),
            intent: intent(
                "Retry LLM calls once (#174)\n\nBack off on 429.\n\nCo-Authored-By: someone <a@example.invalid>\n",
            ),
            test_files: vec!["tests/unit/test_retry.py".into()],
            deleted_tests: vec![],
            code_files: vec!["app/llm.py".into()],
            code_lines: 40,
            test_cmd: "uv run pytest tests/unit -q".into(),
        };
        assert_eq!(t.intent, "Retry LLM calls once (#174)\n\nBack off on 429.");
        let p = prompt(&t);
        assert!(
            p.contains("Retry LLM calls once (#174)\n\nBack off on 429."),
            "{p}"
        );
        assert!(p.contains("- tests/unit/test_retry.py\n"), "{p}");
        assert!(
            p.contains("so that `uv run pytest tests/unit -q` passes"),
            "{p}"
        );
        assert!(
            p.contains("Do not modify, delete or skip those test files"),
            "{p}"
        );
        assert!(
            !p.contains("app/llm.py"),
            "the solution's files are not given away"
        );
    }
}
