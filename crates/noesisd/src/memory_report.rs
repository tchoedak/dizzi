//! MemoryReportAssembler (memory.md section 6): gathers surfacings, the
//! turns they fell in, the prompt after each turn and the store, for the
//! pure report in `noesis_memory::report`; and runs the seeded-recall
//! fixture against the daemon's surfacing config.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use noesis_contracts::{MemoryReport, NewMemory, SeededRecall, ToolEnded};
use noesis_episodes::evidence::PATCH_TOOL;
use noesis_episodes::prompts::{prompts, Prompt};
use noesis_memory::report::{report as build, turn_keys, ReportInput, TurnRecord};
use serde_json::{json, Value};

use crate::config::MemoryConfig;
use crate::memory::MemoryService;
use crate::sources::transcripts::{self, read_tail};
use crate::store::episodes::EpisodeStore;
use crate::store::memory::MemoryStore;

/// Transcripts are read from their end, at most this much.
const TRANSCRIPT_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// The report over surfacings at or after `since`.
pub fn report(
    memory: &MemoryStore,
    episodes: &EpisodeStore,
    user_home: &Path,
    cfg: &MemoryConfig,
    since: i64,
) -> Result<MemoryReport> {
    let surfacings = memory.surfacings_since(since)?;
    let mut prompts_of: HashMap<String, Vec<Prompt>> = HashMap::new();
    let mut turns = HashMap::new();
    for key in turn_keys(&surfacings) {
        let (session, prompt) = &key;
        let eps = episodes.turn(session, prompt.as_deref())?;
        let stops = episodes.turn_stops(session, prompt.as_deref())?;
        let mut next_prompt = None;
        if let (Some(first), Some(last)) = (eps.first(), eps.last()) {
            let end = stops
                .last()
                .map_or(last.ended_at, |s| s.at.max(last.ended_at));
            if !prompts_of.contains_key(session) {
                let ps = session_prompts(episodes, user_home, session)?;
                prompts_of.insert(session.clone(), ps);
            }
            next_prompt = prompts_of[session]
                .iter()
                .find(|p| p.at >= end && p.at > first.ended_at)
                .map(|p| p.text.clone());
        }
        turns.insert(
            key,
            TurnRecord {
                episodes: eps,
                stops,
                next_prompt,
            },
        );
    }
    let (recall_checks, recall_failed) = memory.recall_checks_since(since)?;
    let memories = memory.list(None, true)?;
    let mut r = build(&ReportInput {
        surfacings: &surfacings,
        turns: &turns,
        memories: &memories,
        recall_checks,
        recall_failed,
        since,
    });
    r.seeded = seeded_recall(cfg);
    Ok(r)
}

/// The human's prompts in a session. A transcript that is gone gives none;
/// one that cannot be read is an error.
pub(crate) fn session_prompts(
    episodes: &EpisodeStore,
    user_home: &Path,
    session: &str,
) -> Result<Vec<Prompt>> {
    let path = match episodes.transcript_path(session)? {
        Some(p) => Some(PathBuf::from(p)),
        None => transcripts::find(user_home, session)?,
    };
    match path {
        Some(p) if p.is_file() => Ok(prompts(&read_tail(&p, TRANSCRIPT_MAX_BYTES)?)),
        _ => Ok(Vec::new()),
    }
}

/// Runs the fixture; a failure to run is reported, not hidden.
pub fn seeded_recall(cfg: &MemoryConfig) -> SeededRecall {
    match run_seeded(cfg) {
        Ok(r) => r,
        Err(e) => SeededRecall {
            error: Some(format!("{e:#}")),
            ..SeededRecall::default()
        },
    }
}

/// One scripted tool call and the memories (by fixture name) it should
/// surface.
struct Step {
    session: &'static str,
    what: &'static str,
    tool: &'static str,
    input: Value,
    /// Repo-relative working directory.
    cwd: &'static str,
    output: &'static str,
    expect: &'static [&'static str],
}

/// Memories seeded at known places in a scratch repo, and a session that
/// walks into them the ways real sessions do: a read, a glob, a shell read
/// from a subdirectory, a command with a cue, a Codex patch. It also walks
/// where nothing should surface: a second visit, an unmatched cue, another
/// file, a memory whose verifier no longer holds. Withholding is off, so
/// this measures selection; every other surfacing setting is the daemon's.
fn run_seeded(cfg: &MemoryConfig) -> Result<SeededRecall> {
    let dir = tempfile::tempdir().context("create the fixture directory")?;
    let repo = dir.path().join("repo");
    for (rel, text) in [
        ("src/store/db.rs", "pub fn migrate() {}\n"),
        ("src/api/routes.rs", "pub fn routes() {}\n"),
        ("src/config.rs", "pub struct Config;\n"),
        ("src/lib.rs", "pub fn start() {}\n"),
        ("docs/guide.md", "# Guide\n"),
        ("README.md", "# Seeded\n"),
    ] {
        let p = repo.join(rel);
        fs::create_dir_all(p.parent().context("fixture path has a parent")?)?;
        fs::write(&p, text).with_context(|| format!("write {}", p.display()))?;
    }
    let out = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .context("run git init")?;
    if !out.status.success() {
        bail!("git init failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    let repo = fs::canonicalize(&repo)?;
    let db = dir.path().join("state.db");
    let svc = MemoryService::new(
        Arc::new(MemoryStore::open(&db)?),
        Arc::new(EpisodeStore::open(&db)?),
        MemoryConfig {
            withhold_rate: 0.0,
            ..cfg.clone()
        },
    );

    let seeds: [(&str, &str, Option<&str>, Option<&str>); 6] = [
        ("db", "path:src/store/db.rs", None, None),
        ("api", "path:src/api/*.rs", None, None),
        ("guide", "path:docs/guide.md", None, None),
        ("locked", "cmd:cargo test", Some("database is locked"), None),
        ("config", "path:src/config.rs", None, None),
        (
            "start",
            "path:src/lib.rs",
            None,
            Some("contains:src/lib.rs:fn start"),
        ),
    ];
    let mut ids: HashMap<&str, String> = HashMap::new();
    for (name, place, cue, verifier) in seeds {
        let m = svc.add(&NewMemory {
            cwd: repo.display().to_string(),
            place: place.into(),
            cue: cue.map(str::to_string),
            text: format!("Seeded fact {name}."),
            verifier: verifier.map(str::to_string),
        })?;
        ids.insert(name, m.id);
    }

    let read = |rel: &str| json!({ "file_path": repo.join(rel).display().to_string() });
    let steps = [
        Step {
            session: "s1",
            what: "read a file",
            tool: "Read",
            input: read("src/store/db.rs"),
            cwd: "",
            output: "",
            expect: &["db"],
        },
        Step {
            session: "s1",
            what: "read it again in the session",
            tool: "Read",
            input: read("src/store/db.rs"),
            cwd: "",
            output: "",
            expect: &[],
        },
        Step {
            session: "s2",
            what: "edit a file under a glob",
            tool: "Edit",
            input: read("src/api/routes.rs"),
            cwd: "",
            output: "",
            expect: &["api"],
        },
        Step {
            session: "s3",
            what: "shell read from a subdirectory",
            tool: "Bash",
            input: json!({ "command": "sed -n 1,20p guide.md" }),
            cwd: "docs",
            output: "# Guide",
            expect: &["guide"],
        },
        Step {
            session: "s4",
            what: "command without its cue",
            tool: "Bash",
            input: json!({ "command": "cargo test -p x" }),
            cwd: "",
            output: "test result: ok",
            expect: &[],
        },
        Step {
            session: "s4",
            what: "command with its cue",
            tool: "Bash",
            input: json!({ "command": "cargo test -p x" }),
            cwd: "",
            output: "Error: database is locked",
            expect: &["locked"],
        },
        Step {
            session: "s5",
            what: "Codex patch",
            tool: PATCH_TOOL,
            input: json!({
                "command": "*** Begin Patch\n*** Update File: src/config.rs\n@@\n-a\n+b\n*** End Patch"
            }),
            cwd: "",
            output: "",
            expect: &["config"],
        },
        Step {
            session: "s6",
            what: "read a file with no memory",
            tool: "Read",
            input: read("README.md"),
            cwd: "",
            output: "",
            expect: &[],
        },
        Step {
            session: "s7",
            what: "read a file whose memory no longer holds",
            tool: "Read",
            input: read("src/lib.rs"),
            cwd: "",
            output: "",
            expect: &[],
        },
    ];

    let mut r = SeededRecall::default();
    for (n, step) in steps.iter().enumerate() {
        if step.what.contains("no longer holds") {
            fs::write(repo.join("src/lib.rs"), "pub fn run() {}\n")?;
        }
        let cwd = repo.join(step.cwd);
        let block = svc
            .on_tool_ended(&ToolEnded {
                session_id: step.session.into(),
                prompt_id: Some("p".into()),
                tool_use_id: format!("t{n}"),
                tool_name: step.tool.into(),
                tool_input: step.input.clone(),
                outcome: "ok".into(),
                exit_code: Some(0),
                output_tail: step.output.into(),
                duration_ms: None,
                cwd: Some(cwd.display().to_string()),
                transcript_path: None,
                host: None,
            })
            .unwrap_or_default();
        let got: Vec<&str> = seeds
            .iter()
            .map(|s| s.0)
            .filter(|name| block.contains(&format!("[{},", ids[name])))
            .collect();
        let hits = step.expect.iter().filter(|e| got.contains(e)).count() as u64;
        let extra = got.iter().filter(|g| !step.expect.contains(g)).count() as u64;
        r.expected += step.expect.len() as u64;
        r.surfaced += hits;
        r.unexpected += extra;
        if hits as usize != step.expect.len() || extra > 0 {
            r.misses.push(format!(
                "{}: expected {:?}, got {:?}",
                step.what, step.expect, got
            ));
        }
    }
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeded_recall_is_complete_with_the_default_config() {
        let r = seeded_recall(&MemoryConfig::default());
        assert_eq!(r.error, None);
        assert_eq!(r.misses, Vec::<String>::new());
        assert_eq!((r.expected, r.surfaced, r.unexpected), (5, 5, 0));
    }

    #[test]
    fn seeded_recall_measures_the_surfacing_flags() {
        let off = seeded_recall(&MemoryConfig {
            surface: false,
            ..MemoryConfig::default()
        });
        assert_eq!((off.expected, off.surfaced), (5, 0));
        assert_eq!(off.misses.len(), 5);

        let unchecked = seeded_recall(&MemoryConfig {
            verify_on_recall: false,
            ..MemoryConfig::default()
        });
        assert_eq!(unchecked.unexpected, 1);
        assert!(
            unchecked.misses[0].contains("no longer holds"),
            "{:?}",
            unchecked.misses
        );
    }
}
