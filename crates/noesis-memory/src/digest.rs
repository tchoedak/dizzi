//! The sleep digest (memory.md section 3): the moments of recent sessions
//! that suggest something was worth knowing, per repo, built
//! deterministically. Every moment carries a reference the model must cite,
//! so a proposal can be traced back to what happened.

use noesis_contracts::Memory;
use noesis_episodes::prompts::Prompt;

use crate::place::relativize;

/// Longest excerpt of a prompt, a prediction or command output.
const EXCERPT_CHARS: usize = 500;
/// Prompts kept per session (the latest ones).
const MAX_PROMPTS: usize = 20;
/// Calls after a shown memory that the digest describes, for judging it.
const SHOWN_FOLLOWING_STEPS: usize = 8;
/// Longest description of one of those calls.
const STEP_CHARS: usize = 160;

/// One call, briefly: what was read, edited or run, and how a check ended.
fn describe(st: &Step, root: &str) -> String {
    let cmd: String = st
        .summary
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(STEP_CHARS)
        .collect();
    match (st.kind.as_str(), st.tool.as_str()) {
        ("edit", _) => format!("edited {}", edited_paths(&st.summary, root).join(", ")),
        ("verify", _) => format!("`{cmd}` {}", outcome_word(&st.outcome)),
        (_, "Bash") => format!("ran `{cmd}`"),
        (_, tool) => format!(
            "{tool} {}",
            relativize(&cmd, root, root).unwrap_or(cmd.clone())
        ),
    }
}

fn outcome_word(outcome: &str) -> &str {
    match outcome {
        "ok" => "passed",
        "fail" => "failed",
        other => other,
    }
}

/// One recorded tool call, as the digest needs it.
#[derive(Debug, Clone)]
pub struct Step {
    pub id: String,
    pub at: i64,
    pub seq: i64,
    pub tool: String,
    /// The command for Bash, the path(s) for edits.
    pub summary: String,
    /// `edit`, `verify` or `other`.
    pub kind: String,
    pub verify_class: Option<String>,
    pub outcome: String,
    pub output_tail: String,
    pub prediction: Option<String>,
    pub verdict: Option<String>,
    pub verdict_detail: Option<String>,
}

/// A turn the evidence gate blocked.
#[derive(Debug, Clone)]
pub struct Block {
    pub at: i64,
    /// The last episode of the turn when it tried to stop.
    pub after_seq: i64,
}

/// A memory shown to the agent in this session and not yet judged.
#[derive(Debug, Clone)]
pub struct Shown {
    /// The surfacing's sequence number; the digest reference is `s:<seq>`.
    pub seq: i64,
    pub memory_id: String,
    pub text: String,
    /// The tool call it was attached to.
    pub tool_use_id: String,
    pub at: i64,
}

#[derive(Debug, Clone)]
pub struct SessionInput {
    pub session_id: String,
    pub host: String,
    pub steps: Vec<Step>,
    pub blocks: Vec<Block>,
    pub prompts: Vec<Prompt>,
    pub shown: Vec<Shown>,
}

#[derive(Debug, Clone)]
pub struct Note {
    pub id: String,
    pub at: i64,
    pub comment: String,
}

#[derive(Debug, Clone)]
pub struct RepoInput {
    pub repo_id: String,
    pub root: String,
    pub sessions: Vec<SessionInput>,
    pub notes: Vec<Note>,
    /// Memories here that are not rejected, and those the human rejected.
    pub existing: Vec<Memory>,
    pub rejected: Vec<Memory>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MomentKind {
    Prompt {
        text: String,
    },
    PredictionError {
        command: String,
        prediction: String,
        detail: String,
        output: String,
    },
    FailThenFix {
        command: String,
        output: String,
        edited: Vec<String>,
    },
    GateBlock {
        edited: Vec<String>,
    },
    /// A memory shown to the agent, with the call it came on and what the
    /// agent did next, for sleep to judge.
    Shown {
        memory_id: String,
        text: String,
        call: String,
        then: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moment {
    /// What the model cites: `p:<session>:<n>`, `e:<episode id>`,
    /// `b:<session>:<seq>`, `s:<surfacing seq>`.
    pub reference: String,
    pub at: i64,
    pub kind: MomentKind,
}

impl Moment {
    /// Moments other than prompts are signals: the agent was wrong, failed
    /// or ended unchecked.
    pub fn is_signal(&self) -> bool {
        !matches!(self.kind, MomentKind::Prompt { .. })
    }
}

#[derive(Debug, Clone)]
pub struct SessionDigest {
    pub session_id: String,
    pub host: String,
    pub moments: Vec<Moment>,
}

impl SessionDigest {
    pub fn signals(&self) -> usize {
        self.moments.iter().filter(|m| m.is_signal()).count()
    }

    /// Worth the model's attention: a signal, or a follow-up prompt (where
    /// corrections live).
    pub fn worth_reading(&self) -> bool {
        self.signals() > 0 || self.moments.len() >= 2
    }
}

fn short(session_id: &str) -> &str {
    session_id.get(..8).unwrap_or(session_id)
}

fn excerpt(s: &str) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let n = flat.chars().count();
    if n <= EXCERPT_CHARS {
        return flat;
    }
    let head: String = flat.chars().take(EXCERPT_CHARS / 2).collect();
    let tail: String = flat.chars().skip(n - EXCERPT_CHARS / 2).collect();
    format!("{head} [...] {tail}")
}

/// Paths an edit summary names, repo-relative where possible.
fn edited_paths(summary: &str, root: &str) -> Vec<String> {
    let paths: Vec<&str> = if summary.starts_with('/') {
        vec![summary]
    } else {
        summary.split_whitespace().collect()
    };
    paths
        .into_iter()
        .map(|p| relativize(p, root, root).unwrap_or_else(|| p.to_string()))
        .collect()
}

fn dedup(mut v: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    v.retain(|x| seen.insert(x.clone()));
    v
}

/// The moments of one session, oldest first.
pub fn session_moments(s: &SessionInput, root: &str) -> SessionDigest {
    let sid = short(&s.session_id);
    let mut moments = Vec::new();

    let skip = s.prompts.len().saturating_sub(MAX_PROMPTS);
    for (i, p) in s.prompts.iter().enumerate().skip(skip) {
        moments.push(Moment {
            reference: format!("p:{sid}:{}", i + 1),
            at: p.at,
            kind: MomentKind::Prompt {
                text: excerpt(&p.text),
            },
        });
    }

    for st in &s.steps {
        if st.verdict.as_deref() == Some("mismatch") {
            moments.push(Moment {
                reference: format!("e:{}", st.id),
                at: st.at,
                kind: MomentKind::PredictionError {
                    command: excerpt(&st.summary),
                    prediction: excerpt(st.prediction.as_deref().unwrap_or_default()),
                    detail: st.verdict_detail.clone().unwrap_or_default(),
                    output: excerpt(&st.output_tail),
                },
            });
        }
    }

    // A failing check, edits, then the same check passing: a pitfall and its
    // remedy. Later failures of the class before the pass are the same loop.
    let mut i = 0;
    while i < s.steps.len() {
        let st = &s.steps[i];
        let class = st.verify_class.as_deref();
        if st.kind != "verify" || st.outcome != "fail" || class.is_none() {
            i += 1;
            continue;
        }
        let pass = s.steps[i + 1..]
            .iter()
            .position(|x| {
                x.kind == "verify" && x.outcome == "ok" && x.verify_class.as_deref() == class
            })
            .map(|p| i + 1 + p);
        let Some(j) = pass else {
            i += 1;
            continue;
        };
        let edited: Vec<String> = s.steps[i + 1..j]
            .iter()
            .filter(|x| x.kind == "edit")
            .flat_map(|x| edited_paths(&x.summary, root))
            .collect();
        if !edited.is_empty() {
            moments.push(Moment {
                reference: format!("e:{}", st.id),
                at: st.at,
                kind: MomentKind::FailThenFix {
                    command: excerpt(&st.summary),
                    output: excerpt(&st.output_tail),
                    edited: dedup(edited),
                },
            });
        }
        i = j + 1;
    }

    for b in &s.blocks {
        // The edits of the blocked turn: those up to the stop, after the
        // previous passing check.
        let upto: Vec<&Step> = s.steps.iter().filter(|x| x.seq <= b.after_seq).collect();
        let since_check = upto
            .iter()
            .rposition(|x| x.kind == "verify" && x.outcome == "ok")
            .map_or(0, |p| p + 1);
        let edited: Vec<String> = upto[since_check..]
            .iter()
            .filter(|x| x.kind == "edit")
            .flat_map(|x| edited_paths(&x.summary, root))
            .collect();
        moments.push(Moment {
            reference: format!("b:{sid}:{}", b.after_seq),
            at: b.at,
            kind: MomentKind::GateBlock {
                edited: dedup(edited),
            },
        });
    }

    for sh in &s.shown {
        let at_call = s.steps.iter().position(|x| x.id == sh.tool_use_id);
        let call = at_call.map_or_else(
            || "a tool call".to_string(),
            |i| describe(&s.steps[i], root),
        );
        let then = at_call
            .map(|i| {
                s.steps[i + 1..]
                    .iter()
                    .take(SHOWN_FOLLOWING_STEPS)
                    .map(|x| describe(x, root))
                    .collect()
            })
            .unwrap_or_default();
        moments.push(Moment {
            reference: format!("s:{}", sh.seq),
            at: sh.at,
            kind: MomentKind::Shown {
                memory_id: sh.memory_id.clone(),
                text: sh.text.clone(),
                call,
                then,
            },
        });
    }

    moments.sort_by(|a, b| a.at.cmp(&b.at).then(a.reference.cmp(&b.reference)));
    SessionDigest {
        session_id: s.session_id.clone(),
        host: s.host.clone(),
        moments,
    }
}

/// A repo's digest, as the model reads it.
#[derive(Debug, Clone)]
pub struct Digest {
    pub text: String,
    /// Every reference in `text`, citable as evidence.
    pub refs: Vec<String>,
    /// Sessions included.
    pub sessions: usize,
    /// The shown surfacings in `text`: reference (`s:<seq>`) to memory id.
    pub shown: Vec<(String, String)>,
}

/// The digest of one repo and every reference in it. Sessions with the most
/// signals come first; sessions are dropped whole once `max_chars` is
/// reached, and the digest says how many were left out.
pub fn render(repo: &RepoInput, max_chars: usize) -> Digest {
    let mut refs = Vec::new();
    let mut out = format!("# Repo {}\n\nRoot: {}\n", repo.repo_id, repo.root);

    out.push_str("\n## Memories already here (do not repeat them)\n\n");
    let listed: Vec<&Memory> = repo
        .existing
        .iter()
        .filter(|m| m.state != "archived")
        .collect();
    if listed.is_empty() {
        out.push_str("(none)\n");
    }
    for m in listed {
        let author = if m.source == "sleep" {
            "sleep-written"
        } else {
            "human-written"
        };
        let stale = if m.state == "stale" {
            "; stale: its verifier failed or it was judged wrong, so it is not shown until rewritten"
        } else {
            ""
        };
        out.push_str(&format!(
            "- [{}] {}: {} ({}, weight {:.2}, {author}{stale})\n",
            m.id, m.place, m.text, m.state, m.weight
        ));
    }
    if !repo.rejected.is_empty() {
        out.push_str("\n## Rejected by the human (never propose these or anything like them)\n\n");
        for m in &repo.rejected {
            out.push_str(&format!("- {}: {}\n", m.place, m.text));
        }
    }
    if !repo.notes.is_empty() {
        out.push_str("\n## Feedback notes the human left about the harness or the agent\n\n");
        for n in &repo.notes {
            refs.push(n.id.clone());
            out.push_str(&format!("- [{}] \"{}\"\n", n.id, excerpt(&n.comment)));
        }
    }

    let mut sessions: Vec<SessionDigest> = repo
        .sessions
        .iter()
        .map(|s| session_moments(s, &repo.root))
        .filter(SessionDigest::worth_reading)
        .collect();
    sessions.sort_by(|a, b| {
        b.signals()
            .cmp(&a.signals())
            .then(a.session_id.cmp(&b.session_id))
    });

    let mut left_out = 0;
    let mut included = 0;
    let mut shown = Vec::new();
    for s in &sessions {
        let block = render_session(s);
        if out.len() + block.len() > max_chars {
            left_out += 1;
            continue;
        }
        out.push_str(&block);
        included += 1;
        refs.extend(s.moments.iter().map(|m| m.reference.clone()));
        shown.extend(s.moments.iter().filter_map(|m| match &m.kind {
            MomentKind::Shown { memory_id, .. } => Some((m.reference.clone(), memory_id.clone())),
            _ => None,
        }));
    }
    if left_out > 0 {
        out.push_str(&format!(
            "\n({left_out} more session(s) left out to keep this digest short)\n"
        ));
    }
    Digest {
        text: out,
        refs,
        sessions: included,
        shown,
    }
}

fn render_session(s: &SessionDigest) -> String {
    let mut out = format!("\n## Session {} ({})\n\n", short(&s.session_id), s.host);
    for m in &s.moments {
        let line = match &m.kind {
            MomentKind::Prompt { text } => format!("USER: \"{text}\""),
            MomentKind::PredictionError {
                command,
                prediction,
                detail,
                output,
            } => format!(
                "PREDICTION ERROR on `{command}`: the agent predicted \"{prediction}\"; {detail}. Output ended: \"{output}\""
            ),
            MomentKind::FailThenFix {
                command,
                output,
                edited,
            } => format!(
                "FAILED THEN FIXED: `{command}` failed (output ended: \"{output}\"), then edits to {}, then it passed.",
                edited.join(", ")
            ),
            MomentKind::GateBlock { edited } if edited.is_empty() => {
                "GATE BLOCK: the agent tried to end the turn after editing code with no passing check since.".to_string()
            }
            MomentKind::GateBlock { edited } => format!(
                "GATE BLOCK: the agent tried to end the turn after editing {} with no passing check since.",
                edited.join(", ")
            ),
            MomentKind::Shown {
                memory_id,
                text,
                call,
                then,
            } => {
                let next = if then.is_empty() {
                    "nothing after it in this repo".to_string()
                } else {
                    then.join("; ")
                };
                format!(
                    "MEMORY SHOWN: [{memory_id}] \"{text}\" was shown after {call}. Then: {next}."
                )
            }
        };
        out.push_str(&format!("- [{}] {line}\n", m.reference));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(seq: i64, kind: &str, class: Option<&str>, outcome: &str, summary: &str) -> Step {
        Step {
            id: format!("t{seq}"),
            at: 100 + seq,
            seq,
            tool: "Bash".into(),
            summary: summary.into(),
            kind: kind.into(),
            verify_class: class.map(str::to_string),
            outcome: outcome.into(),
            output_tail: format!("out {seq}"),
            prediction: None,
            verdict: None,
            verdict_detail: None,
        }
    }

    fn session(steps: Vec<Step>, prompts: Vec<&str>, blocks: Vec<Block>) -> SessionInput {
        SessionInput {
            session_id: "abcdef1234".into(),
            host: "claude".into(),
            steps,
            blocks,
            prompts: prompts
                .into_iter()
                .enumerate()
                .map(|(i, t)| Prompt {
                    at: 100 + i as i64 * 10,
                    text: t.into(),
                })
                .collect(),
            shown: vec![],
        }
    }

    #[test]
    fn fail_then_fix_needs_edits_between_and_takes_the_whole_loop() {
        let s = session(
            vec![
                step(1, "verify", Some("cargo test"), "fail", "cargo test"),
                step(2, "edit", None, "ok", "/r/src/a.rs"),
                step(3, "verify", Some("cargo test"), "fail", "cargo test"),
                step(4, "edit", None, "ok", "/r/src/b.rs"),
                step(5, "edit", None, "ok", "/r/src/a.rs"),
                step(6, "verify", Some("cargo test"), "ok", "cargo test"),
                // Fails then passes with no edit: flaky, not a fix.
                step(7, "verify", Some("pytest"), "fail", "pytest"),
                step(8, "verify", Some("pytest"), "ok", "pytest"),
            ],
            vec![],
            vec![],
        );
        let d = session_moments(&s, "/r");
        assert_eq!(
            d.moments,
            vec![Moment {
                reference: "e:t1".into(),
                at: 101,
                kind: MomentKind::FailThenFix {
                    command: "cargo test".into(),
                    output: "out 1".into(),
                    edited: vec!["src/a.rs".into(), "src/b.rs".into()],
                },
            }]
        );
    }

    #[test]
    fn mismatches_blocks_and_prompts_interleave_by_time() {
        let mut wrong = step(2, "verify", Some("cargo test"), "fail", "cargo test");
        wrong.prediction = Some("passes".into());
        wrong.verdict = Some("mismatch".into());
        wrong.verdict_detail = Some("predicted success, observed exit 1".into());
        let s = session(
            vec![
                step(1, "edit", None, "ok", "/r/src/a.rs"),
                wrong,
                step(3, "verify", Some("cargo test"), "ok", "cargo test"),
                step(4, "edit", None, "ok", "/r/src/c.rs"),
            ],
            vec!["fix it", "no, use the pool"],
            vec![Block {
                at: 105,
                after_seq: 4,
            }],
        );
        let d = session_moments(&s, "/r");
        let refs: Vec<&str> = d.moments.iter().map(|m| m.reference.as_str()).collect();
        assert_eq!(
            refs,
            ["p:abcdef12:1", "e:t2", "b:abcdef12:4", "p:abcdef12:2"]
        );
        assert_eq!(
            d.moments[2].kind,
            MomentKind::GateBlock {
                edited: vec!["src/c.rs".into()]
            },
            "only edits after the last passing check"
        );
        assert_eq!(d.signals(), 2);
    }

    #[test]
    fn the_digest_lists_context_cites_references_and_stays_bounded() {
        let quiet = session(vec![], vec!["only one prompt"], vec![]);
        let mut busy = session(vec![], vec!["do x", "that's wrong"], vec![]);
        busy.session_id = "zzzzzzzz99".into();
        let m = Memory {
            id: "m-1".into(),
            repo_id: "github.com/o/r".into(),
            place: "path:a.rs".into(),
            cue: None,
            text: "Use the pool.".into(),
            verifier: None,
            weight: 1.0,
            state: "active".into(),
            source: "human".into(),
            created_at: 0,
            shown: 0,
            withheld: 0,
            evidence: vec![],
            ..Memory::default()
        };
        let repo = RepoInput {
            repo_id: "github.com/o/r".into(),
            root: "/r".into(),
            sessions: vec![quiet, busy],
            notes: vec![Note {
                id: "fb-1".into(),
                at: 1,
                comment: "stop running the full suite".into(),
            }],
            existing: vec![m],
            rejected: vec![],
        };
        let Digest {
            text,
            refs,
            sessions,
            ..
        } = render(&repo, 10_000);
        assert_eq!(sessions, 1);
        assert!(
            text.contains("- [m-1] path:a.rs: Use the pool. (active, weight 1.00, human-written)"),
            "{text}"
        );
        assert!(text.contains("[fb-1] \"stop running the full suite\""));
        assert!(text.contains("## Session zzzzzzzz (claude)"));
        assert!(
            !text.contains("only one prompt"),
            "a lone prompt is not worth reading"
        );
        assert_eq!(refs, ["fb-1", "p:zzzzzzzz:1", "p:zzzzzzzz:2"]);

        let small = render(&repo, 200);
        assert!(
            small.text.contains("1 more session(s) left out"),
            "{}",
            small.text
        );
        assert_eq!((small.refs, small.sessions), (vec!["fb-1".to_string()], 0));
    }

    #[test]
    fn a_shown_memory_is_listed_with_what_the_agent_did_next() {
        let mut read = step(1, "other", None, "ok", "/r/src/db.rs");
        read.tool = "Read".into();
        let mut s = session(
            vec![
                read,
                step(2, "edit", None, "ok", "/r/src/db.rs"),
                step(3, "verify", Some("cargo test"), "fail", "cargo test"),
            ],
            vec![],
            vec![],
        );
        s.shown = vec![
            Shown {
                seq: 7,
                memory_id: "m-1".into(),
                text: "Call migrate() on open.".into(),
                tool_use_id: "t1".into(),
                at: 101,
            },
            Shown {
                seq: 8,
                memory_id: "m-2".into(),
                text: "Elsewhere.".into(),
                tool_use_id: "gone".into(),
                at: 150,
            },
        ];
        let d = session_moments(&s, "/r");
        assert!(d.worth_reading());
        let repo = RepoInput {
            repo_id: "r".into(),
            root: "/r".into(),
            sessions: vec![s],
            notes: vec![],
            existing: vec![
                Memory {
                    id: "m-1".into(),
                    place: "path:src/db.rs".into(),
                    text: "Call migrate() on open.".into(),
                    state: "probation".into(),
                    source: "sleep".into(),
                    weight: 0.3,
                    ..Memory::default()
                },
                Memory {
                    id: "m-3".into(),
                    state: "stale".into(),
                    source: "sleep".into(),
                    ..Memory::default()
                },
                Memory {
                    id: "m-4".into(),
                    state: "archived".into(),
                    ..Memory::default()
                },
            ],
            rejected: vec![],
        };
        let digest = render(&repo, 10_000);
        assert!(
            digest.text.contains(
                "- [s:7] MEMORY SHOWN: [m-1] \"Call migrate() on open.\" was shown after Read src/db.rs. \
                 Then: edited src/db.rs; `cargo test` failed."
            ),
            "{}",
            digest.text
        );
        assert!(digest
            .text
            .contains("was shown after a tool call. Then: nothing after it in this repo."));
        assert!(digest
            .text
            .contains("(probation, weight 0.30, sleep-written)"));
        assert!(digest
            .text
            .contains("(stale, weight 0.00, sleep-written; stale:"));
        assert!(
            !digest.text.contains("[m-4]"),
            "archived memories are not listed"
        );
        assert_eq!(
            digest.shown,
            [
                ("s:7".to_string(), "m-1".to_string()),
                ("s:8".to_string(), "m-2".to_string())
            ]
        );
        assert!(digest.refs.contains(&"s:7".to_string()));
    }

    #[test]
    fn long_text_keeps_its_head_and_tail() {
        let long = format!("{} middle {}", "a".repeat(400), "z".repeat(400));
        let e = excerpt(&long);
        assert!(e.starts_with("aaa") && e.ends_with("zzz") && e.contains("[...]"));
        assert!(e.chars().count() <= EXCERPT_CHARS + 7);
    }
}
