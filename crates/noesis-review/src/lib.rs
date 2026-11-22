//! Pure second-model review rules (build item 5, review.md): which turns are
//! reviewed, the reviewer's brief and answer, the wake message and the
//! report. No IO: noesisd gathers the records and runs the reviewer.

pub mod brief;
pub mod findings;
pub mod report;

use noesis_episodes::gate::{evaluate, GateDecision, TurnEvent};

/// How bad a finding is, `P0` worst.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    P0,
    P1,
    P2,
    P3,
}

impl Severity {
    pub const ALL: [Severity; 4] = [Severity::P0, Severity::P1, Severity::P2, Severity::P3];

    pub fn parse(s: &str) -> Option<Severity> {
        Self::ALL.into_iter().find(|v| v.name() == s.trim())
    }

    pub fn name(self) -> &'static str {
        match self {
            Severity::P0 => "P0",
            Severity::P1 => "P1",
            Severity::P2 => "P2",
            Severity::P3 => "P3",
        }
    }

    /// At least as severe as `threshold`.
    pub fn reaches(self, threshold: Severity) -> bool {
        self <= threshold
    }
}

/// Why a stop is not reviewed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    /// Only Claude Code can wake a session from a background hook.
    NotClaudeCode,
    /// The continuation a review woke.
    FixTurn,
    NoEdits,
    /// The evidence gate blocks this stop: the turn continues, and is
    /// reviewed at the stop after its checks pass.
    GateBlocks,
    DailyLimit,
}

/// What a stop looks like to the review.
pub struct StopFacts<'a> {
    pub events: &'a [TurnEvent],
    pub stop_hook_active: bool,
    pub evidence_gate: bool,
    pub claude_code: bool,
    pub fix_turn: bool,
    pub reviews_today: u32,
    pub daily_limit: u32,
}

/// Whether this stop's turn gets a review (review.md section 1). The one
/// review per turn rule is the store's claim, not decided here.
pub fn eligible(f: &StopFacts) -> Result<(), Skip> {
    if !f.claude_code {
        return Err(Skip::NotClaudeCode);
    }
    if f.fix_turn {
        return Err(Skip::FixTurn);
    }
    if !f.events.contains(&TurnEvent::CodeEdit) {
        return Err(Skip::NoEdits);
    }
    if f.evidence_gate
        && matches!(
            evaluate(f.events, f.stop_hook_active),
            GateDecision::Block(_)
        )
    {
        return Err(Skip::GateBlocks);
    }
    if f.reviews_today >= f.daily_limit {
        return Err(Skip::DailyLimit);
    }
    Ok(())
}

/// A review in this session that woke it.
#[derive(Debug, Clone)]
pub struct Woken {
    pub id: String,
    pub ended_at: i64,
    pub fix_prompt_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FixLink {
    /// This prompt is already a review's fix turn.
    Linked,
    /// This stop starts the fix turn of the review with this id.
    Link(String),
    NotFix,
}

/// Whether a stop belongs to the turn a review woke. A woken turn has a
/// new prompt id and `stop_hook_active` (spike review-async-rewake), and its
/// first tool call, if any, comes after the review ended. A turn that was
/// itself claimed for review is never a fix turn.
pub fn fix_link(
    prompt_id: &str,
    stop_hook_active: bool,
    first_call_at: Option<i64>,
    claimed: bool,
    woken: &[Woken],
) -> FixLink {
    if woken
        .iter()
        .any(|w| w.fix_prompt_id.as_deref() == Some(prompt_id))
    {
        return FixLink::Linked;
    }
    if !stop_hook_active || claimed {
        return FixLink::NotFix;
    }
    woken
        .iter()
        .filter(|w| w.fix_prompt_id.is_none())
        .filter(|w| match first_call_at {
            Some(at) => at >= w.ended_at,
            None => true,
        })
        .max_by_key(|w| w.ended_at)
        .map_or(FixLink::NotFix, |w| FixLink::Link(w.id.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use TurnEvent::*;

    fn facts(events: &[TurnEvent]) -> StopFacts<'_> {
        StopFacts {
            events,
            stop_hook_active: false,
            evidence_gate: true,
            claude_code: true,
            fix_turn: false,
            reviews_today: 0,
            daily_limit: 30,
        }
    }

    #[test]
    fn only_verified_turns_with_edits_are_reviewed() {
        let verified = [CodeEdit, Verification { ok: true }];
        assert_eq!(eligible(&facts(&verified)), Ok(()));
        assert_eq!(eligible(&facts(&[Other])), Err(Skip::NoEdits));
        assert_eq!(eligible(&facts(&[CodeEdit])), Err(Skip::GateBlocks));
        // The stop after a gate block is reviewed.
        let after_block = StopFacts {
            stop_hook_active: true,
            ..facts(&[CodeEdit])
        };
        assert_eq!(eligible(&after_block), Ok(()));
        // With the gate off, nothing blocks, so the turn is reviewed now.
        let gate_off = StopFacts {
            evidence_gate: false,
            ..facts(&[CodeEdit])
        };
        assert_eq!(eligible(&gate_off), Ok(()));
    }

    #[test]
    fn fix_turns_hosts_and_the_limit_skip() {
        let ev = [CodeEdit, Verification { ok: true }];
        let f = |g: fn(&mut StopFacts)| {
            let mut x = facts(&ev);
            g(&mut x);
            eligible(&x)
        };
        assert_eq!(f(|x| x.claude_code = false), Err(Skip::NotClaudeCode));
        assert_eq!(f(|x| x.fix_turn = true), Err(Skip::FixTurn));
        assert_eq!(f(|x| x.reviews_today = 30), Err(Skip::DailyLimit));
    }

    #[test]
    fn a_woken_continuation_is_linked_once() {
        let w = |id: &str, ended_at, fix: Option<&str>| Woken {
            id: id.into(),
            ended_at,
            fix_prompt_id: fix.map(str::to_string),
        };
        let woken = [w("r1", 100, None), w("r0", 50, Some("f0"))];
        let link = |p, active, at, claimed| fix_link(p, active, at, claimed, &woken);
        assert_eq!(
            link("f1", true, Some(120), false),
            FixLink::Link("r1".into())
        );
        assert_eq!(link("f1", true, None, false), FixLink::Link("r1".into()));
        assert_eq!(link("f0", true, Some(60), false), FixLink::Linked);
        // A human turn, or a continuation that began before the review ended.
        assert_eq!(link("h", false, Some(120), false), FixLink::NotFix);
        assert_eq!(link("g", true, Some(90), false), FixLink::NotFix);
        // The reviewed turn's own later stop, even in the same second.
        assert_eq!(link("p1", true, Some(100), true), FixLink::NotFix);
    }

    #[test]
    fn severities_order_worst_first() {
        assert!(Severity::P0.reaches(Severity::P1));
        assert!(Severity::P1.reaches(Severity::P1));
        assert!(!Severity::P2.reaches(Severity::P1));
        assert_eq!(Severity::parse(" P3 "), Some(Severity::P3));
        assert_eq!(Severity::parse("high"), None);
    }
}
