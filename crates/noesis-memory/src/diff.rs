//! The memory diff a sleep run leaves for the human (3.5): what was added
//! and why, what was judged and revised, which memories changed state, what
//! was proposed and dropped, what failed.

use noesis_contracts::{MemoryChange, SleepReport};

/// One line for the inbox.
pub fn summary(r: &SleepReport) -> String {
    let sum = |f: fn(&noesis_contracts::SleepRepoResult) -> usize| -> usize {
        r.repos.iter().map(f).sum()
    };
    let added = sum(|x| x.added.len());
    let dropped = sum(|x| x.dropped.len());
    let judged = sum(|x| x.judged.len());
    let revised = sum(|x| x.revised.len());
    let moved = r
        .changes
        .iter()
        .filter(|c| c.from_state != c.to_state)
        .count();
    let failed = r.repos.iter().filter(|x| x.error.is_some()).count();
    let mut s = format!(
        "{added} memor{} added, {dropped} proposal{} dropped",
        if added == 1 { "y" } else { "ies" },
        if dropped == 1 { "" } else { "s" },
    );
    if judged > 0 {
        s.push_str(&format!(", {judged} judged"));
    }
    if revised > 0 {
        s.push_str(&format!(", {revised} revised"));
    }
    if moved > 0 {
        s.push_str(&format!(", {moved} changed state"));
    }
    s.push_str(&format!(
        ", {} repo{}",
        r.repos.len(),
        if r.repos.len() == 1 { "" } else { "s" }
    ));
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
        if !repo.revised.is_empty() {
            out.push_str("\n### Revised (sleep's own memories)\n\n");
            for v in &repo.revised {
                let head = match (v.action.as_str(), v.into.as_deref()) {
                    ("merge", Some(into)) => format!("merged `{}` into `{into}`", v.memory_id),
                    (action, _) => format!("{action} `{}`", v.memory_id),
                };
                out.push_str(&format!("- {head}: {}\n", v.why));
                if let Some(t) = &v.text {
                    out.push_str(&format!("  - text: {t}\n"));
                }
                if let Some(x) = &v.verifier {
                    out.push_str(&format!("  - verifier: `{x}`\n"));
                }
            }
        }
        if !repo.judged.is_empty() {
            out.push_str("\n### Surfacings judged\n\n");
            for j in &repo.judged {
                out.push_str(&format!(
                    "- `{}` `{}`: **{}** ({})\n",
                    j.reference, j.memory_id, j.judgment, j.why
                ));
            }
        }
        if !repo.dropped.is_empty() {
            out.push_str("\n### Proposed and dropped\n\n");
            for d in &repo.dropped {
                out.push_str(&format!("- `{}`: {} ({})\n", d.place, d.text, d.reason));
            }
        }
    }
    render_changes(&mut out, &r.changes);
    out
}

/// State changes in full; weight-only changes (decay, small boosts) as a
/// count, since every memory of a worked-in repo decays each sleep.
fn render_changes(out: &mut String, changes: &[MemoryChange]) {
    let (moved, weighed): (Vec<&MemoryChange>, Vec<&MemoryChange>) =
        changes.iter().partition(|c| c.from_state != c.to_state);
    if moved.is_empty() && weighed.is_empty() {
        return;
    }
    out.push_str("\n## Weights and states\n\n");
    for c in &moved {
        out.push_str(&format!(
            "- `{}` at `{}` ({}): {} {:.2} -> **{}** {:.2} ({}): {}\n",
            c.memory_id,
            c.place,
            c.repo_id,
            c.from_state,
            c.from_weight,
            c.to_state,
            c.to_weight,
            c.reasons.join(", "),
            c.text
        ));
    }
    if !weighed.is_empty() {
        out.push_str(&format!(
            "- {} other memor{} changed weight only (decay, verifier passes, use).\n",
            weighed.len(),
            if weighed.len() == 1 { "y" } else { "ies" }
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use noesis_contracts::{
        DroppedProposal, JudgedSurfacing, Memory, MemoryRevision, SleepRepoResult,
    };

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
            ..Memory::default()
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
                    judged: vec![JudgedSurfacing {
                        reference: "s:7".into(),
                        memory_id: "m-0".into(),
                        judgment: "used".into(),
                        why: "followed it".into(),
                    }],
                    revised: vec![MemoryRevision {
                        action: "merge".into(),
                        memory_id: "m-2".into(),
                        into: Some("m-0".into()),
                        text: None,
                        verifier: None,
                        why: "same claim".into(),
                    }],
                    error: None,
                },
                SleepRepoResult {
                    repo_id: "github.com/o/b".into(),
                    sessions: 1,
                    moments: 3,
                    added: vec![],
                    dropped: vec![],
                    judged: vec![],
                    revised: vec![],
                    error: Some("codex timed out".into()),
                },
            ],
            diff_path: None,
            error: None,
            changes: vec![
                change(
                    "m-3",
                    "active",
                    "stale",
                    &["decay x0.85", "verifier failed"],
                ),
                change("m-4", "active", "active", &["decay x0.85"]),
                change("m-5", "active", "active", &["decay x0.72"]),
            ],
        };
        assert_eq!(
            summary(&r),
            "1 memory added, 1 proposal dropped, 1 judged, 1 revised, 1 changed state, 2 repos, 1 failed"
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
        assert!(d.contains("- `s:7` `m-0`: **used** (followed it)"), "{d}");
        assert!(d.contains("- merged `m-2` into `m-0`: same claim"), "{d}");
        assert!(
            d.contains("- `m-3` at `path:a.rs` (r): active 1.00 -> **stale** 0.85 (decay x0.85, verifier failed): t"),
            "{d}"
        );
        assert!(d.contains("- 2 other memories changed weight only"), "{d}");
    }

    fn change(id: &str, from: &str, to: &str, reasons: &[&str]) -> MemoryChange {
        MemoryChange {
            memory_id: id.into(),
            repo_id: "r".into(),
            place: "path:a.rs".into(),
            text: "t".into(),
            from_state: from.into(),
            to_state: to.into(),
            from_weight: 1.0,
            to_weight: 0.85,
            reasons: reasons.iter().map(|r| r.to_string()).collect(),
        }
    }
}
