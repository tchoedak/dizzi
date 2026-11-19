//! The memory diff a sleep run leaves for the human (3.5): what was added
//! and why, what was proposed and dropped, what failed.

use noesis_contracts::SleepReport;

/// One line for the inbox.
pub fn summary(r: &SleepReport) -> String {
    let added: usize = r.repos.iter().map(|x| x.added.len()).sum();
    let dropped: usize = r.repos.iter().map(|x| x.dropped.len()).sum();
    let failed = r.repos.iter().filter(|x| x.error.is_some()).count();
    let mut s = format!(
        "{added} memor{} added, {dropped} proposal{} dropped, {} repo{}",
        if added == 1 { "y" } else { "ies" },
        if dropped == 1 { "" } else { "s" },
        r.repos.len(),
        if r.repos.len() == 1 { "" } else { "s" },
    );
    if failed > 0 {
        s.push_str(&format!(", {failed} failed"));
    }
    s
}

/// The diff as markdown. `when` is the run's start, formatted.
pub fn render(r: &SleepReport, when: &str, since: &str) -> String {
    let mut out = format!(
        "# Noesis sleep {}\n\n{when} UTC, sessions since {since} UTC. Status: **{}**. {}.\n",
        r.run_id,
        r.status,
        summary(r)
    );
    if r.status == "dry-run" {
        out.push_str("\nDry run: nothing was written.\n");
    }
    if let Some(e) = &r.error {
        out.push_str(&format!("\nRun error: {e}\n"));
    }
    if r.repos.is_empty() {
        out.push_str("\nNo session since the last run had anything worth consolidating.\n");
    }
    for repo in &r.repos {
        out.push_str(&format!(
            "\n## {}\n\n{} session(s), {} moment(s) read.\n",
            repo.repo_id, repo.sessions, repo.moments
        ));
        if let Some(e) = &repo.error {
            out.push_str(&format!("\n**Nothing written for this repo:** {e}\n"));
        }
        if !repo.added.is_empty() {
            out.push_str("\n### Added (unreviewed; `noesis memory reject <id>` to veto)\n\n");
            for m in &repo.added {
                out.push_str(&format!("- `{}` at `{}`: {}\n", m.id, m.place, m.text));
                if let Some(c) = &m.cue {
                    out.push_str(&format!("  - cue: `{c}`\n"));
                }
                if let Some(v) = &m.verifier {
                    out.push_str(&format!("  - verifier: `{v}`\n"));
                }
                out.push_str(&format!("  - evidence: {}\n", m.evidence.join(", ")));
            }
        }
        if !repo.dropped.is_empty() {
            out.push_str("\n### Proposed and dropped\n\n");
            for d in &repo.dropped {
                out.push_str(&format!("- `{}`: {} ({})\n", d.place, d.text, d.reason));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use noesis_contracts::{DroppedProposal, Memory, SleepRepoResult};

    #[test]
    fn the_diff_shows_additions_with_evidence_and_drops_with_reasons() {
        let m = Memory {
            id: "m-1".into(),
            repo_id: "r".into(),
            place: "path:src/db.rs".into(),
            cue: None,
            text: "Call migrate() on open.".into(),
            verifier: Some("contains:src/db.rs:fn migrate".into()),
            weight: 0.3,
            state: "probation".into(),
            source: "sleep".into(),
            created_at: 0,
            shown: 0,
            withheld: 0,
            evidence: vec!["e:t1".into(), "p:abc:2".into()],
        };
        let r = SleepReport {
            run_id: "sleep-1".into(),
            status: "failed".into(),
            since: 0,
            repos: vec![
                SleepRepoResult {
                    repo_id: "github.com/o/a".into(),
                    sessions: 2,
                    moments: 9,
                    added: vec![m],
                    dropped: vec![DroppedProposal {
                        place: "path:x.rs".into(),
                        text: "y".into(),
                        reason: "matches no file".into(),
                    }],
                    error: None,
                },
                SleepRepoResult {
                    repo_id: "github.com/o/b".into(),
                    sessions: 1,
                    moments: 3,
                    added: vec![],
                    dropped: vec![],
                    error: Some("codex timed out".into()),
                },
            ],
            diff_path: None,
            error: None,
        };
        assert_eq!(
            summary(&r),
            "1 memory added, 1 proposal dropped, 2 repos, 1 failed"
        );
        let d = render(&r, "2026-11-20 03:00", "2026-11-19 03:00");
        assert!(
            d.contains("- `m-1` at `path:src/db.rs`: Call migrate() on open."),
            "{d}"
        );
        assert!(d.contains("evidence: e:t1, p:abc:2"));
        assert!(d.contains("verifier: `contains:src/db.rs:fn migrate`"));
        assert!(d.contains("`path:x.rs`: y (matches no file)"));
        assert!(d.contains("**Nothing written for this repo:** codex timed out"));
    }
}
