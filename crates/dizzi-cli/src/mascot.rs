//! The mascot: a face in brackets. One face per state, shown in the
//! banner, the prompt and each finished turn's line.

use std::time::Duration;

use dizzi_loop::header::Ledger;

use crate::focus::{Line, Style};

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

/// How long the prompt stays still after a key before its z's breathe.
pub const BREATH_PAUSE: Duration = Duration::from_millis(2500);
/// How long each of the breath's frames shows.
pub const BREATH_STEP: Duration = Duration::from_millis(900);

/// The z's beside the face at the prompt, three columns a frame so the text
/// after them never moves: they build up one at a time, each fainter than
/// the one before, rest, and fade. The first frame is the still one.
const BREATH: [[Option<Style>; 3]; 6] = {
    const D: Option<Style> = Some(Style::Dim);
    const F: Option<Style> = Some(Style::Faint);
    [
        [D, None, None],
        [D, F, None],
        [D, F, F],
        [D, F, F],
        [F, F, None],
        [F, None, None],
    ]
};

/// The breath's frame after `idle` without a key: the still one until
/// `BREATH_PAUSE`, then one every `BREATH_STEP`.
pub fn breath(idle: Duration) -> usize {
    match idle.checked_sub(BREATH_PAUSE) {
        None => 0,
        Some(d) => (d.as_millis() / BREATH_STEP.as_millis()) as usize % BREATH.len(),
    }
}

/// Frame `n` of the breath, three columns wide.
pub fn zs(n: usize) -> Line {
    BREATH[n % BREATH.len()]
        .iter()
        .fold(Line::new(), |l, z| match z {
            Some(style) => l.push(*style, "ᶻ"),
            None => l.push(Style::Plain, " "),
        })
}

#[cfg(test)]
mod tests {
    use dizzi_loop::header::{Check, CheckResult};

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

    #[test]
    fn the_zs_rest_after_a_key_then_breathe_in_a_fixed_three_columns() {
        let ms = Duration::from_millis;
        assert_eq!(breath(ms(0)), 0);
        assert_eq!(breath(BREATH_PAUSE - ms(1)), 0);
        assert_eq!(breath(BREATH_PAUSE), 0);
        assert_eq!(breath(BREATH_PAUSE + BREATH_STEP), 1);
        assert_eq!(breath(BREATH_PAUSE + BREATH_STEP * 2), 2);
        assert_eq!(breath(BREATH_PAUSE + BREATH_STEP * 6), 0);
        for n in 0..BREATH.len() {
            assert_eq!(zs(n).width(), 3, "frame {n}");
        }
        assert_eq!(zs(0).render(None), "ᶻ  ");
        assert_eq!(zs(2).render(None), "ᶻᶻᶻ");
        // Each z is no louder than the one before it.
        assert_eq!(
            zs(1).0,
            vec![
                (Style::Dim, "ᶻ".to_string()),
                (Style::Faint, "ᶻ".to_string()),
                (Style::Plain, " ".to_string())
            ]
        );
    }
}
