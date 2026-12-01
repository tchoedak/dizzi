//! The mascot: a face in brackets. One face per state, shown in the
//! banner, the prompt and each finished turn's line.

use noesis_loop::header::Ledger;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Face {
    /// Waiting for the human, nothing to report.
    Idle,
    /// Thinking or running a tool.
    Busy,
    /// Done, and a check passed after the last code edit.
    Verified,
    /// Done, but code changed after the last passing check.
    Unverified,
    /// Stopped short: interrupted, refused, out of steps.
    Stopped,
}

impl Face {
    pub fn glyph(self) -> &'static str {
        match self {
            Face::Idle => "[-_-]",
            Face::Busy => "[o_o]",
            Face::Verified => "[^_^]",
            Face::Unverified => "[°_°]",
            Face::Stopped => "[x_x]",
        }
    }

    /// How a turn that stopped for `stop_reason` left the work.
    pub fn after(stop_reason: &str, ledger: &Ledger) -> Face {
        match stop_reason {
            "interrupted" | "refusal" | "max_steps" => Face::Stopped,
            _ => match ledger.verified() {
                Some(true) => Face::Verified,
                Some(false) => Face::Unverified,
                None => Face::Idle,
            },
        }
    }
}

/// The face asleep, for the banner and the last line.
pub const DOZING: &str = "[-_-]ᶻ";

#[cfg(test)]
mod tests {
    use noesis_loop::header::{Check, CheckResult};

    use super::*;

    #[test]
    fn the_face_after_a_turn_says_whether_the_last_edit_was_checked() {
        let mut l = Ledger::default();
        assert_eq!(Face::after("end_turn", &l), Face::Idle);
        l.last_edit = Some(3);
        assert_eq!(Face::after("end_turn", &l), Face::Unverified);
        l.last_check = Some(Check {
            command: "cargo test".into(),
            result: CheckResult::Passed,
            step: 4,
        });
        assert_eq!(Face::after("end_turn", &l), Face::Verified);
        l.last_edit = Some(5);
        assert_eq!(Face::after("end_turn", &l), Face::Unverified);
        assert_eq!(Face::after("interrupted", &l), Face::Stopped);
        assert_eq!(Face::Verified.glyph(), "[^_^]");
    }
}
