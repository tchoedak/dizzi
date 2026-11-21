//! Deterministic reshaping during sleep (memory.md section 3, slice 3):
//! downscaling (3.3), strengthening on use and on a passing verifier,
//! weakening on a wrong judgment or a failing verifier, spaced verification
//! (4.4) and archiving. Pure: the daemon runs the verifiers and stores the
//! result, the eval can replay it.

use noesis_contracts::Memory;

/// A surfacing judged `used` strengthens its memory by this much.
pub const USED_BOOST: f64 = 0.3;
/// A passing verifier strengthens its memory by this much.
pub const VERIFY_BOOST: f64 = 0.05;
/// Below this weight a memory is archived.
pub const ARCHIVE_BELOW: f64 = 0.1;
/// Spaced verification starts at one day and doubles on each pass.
pub const FIRST_INTERVAL_DAYS: u32 = 1;
pub const MAX_INTERVAL_DAYS: u32 = 64;
const DAY: i64 = 86_400;

/// States reshaping acts on. Rejected and archived memories are final.
pub fn is_live(state: &str) -> bool {
    matches!(state, "active" | "probation" | "stale")
}

/// Whether the memory's verifier should run in this sleep.
pub fn verify_due(m: &Memory, now: i64) -> bool {
    m.verifier.is_some() && is_live(&m.state) && m.next_verify_at.map_or(true, |t| t <= now)
}

/// After a verifier run: a pass strengthens, confirms a probation memory
/// and doubles the interval; a failure marks it stale and restarts the
/// interval. A pass does not revive a stale memory: it may be stale for a
/// wrong judgment, so only a rewrite brings it back.
pub fn verified(m: &mut Memory, passed: bool, now: i64) -> &'static str {
    let interval = if passed {
        m.verify_interval_days
            .map_or(FIRST_INTERVAL_DAYS * 2, |d| d.saturating_mul(2))
            .min(MAX_INTERVAL_DAYS)
    } else {
        FIRST_INTERVAL_DAYS
    };
    m.verify_interval_days = Some(interval);
    m.next_verify_at = Some(now + i64::from(interval) * DAY);
    if passed {
        m.weight = (m.weight + VERIFY_BOOST).min(1.0);
        if m.state == "probation" {
            m.state = "active".into();
        }
        "verifier passed"
    } else {
        m.state = "stale".into();
        "verifier failed"
    }
}

/// Downscaling: every live memory loses weight each sleep; one without a
/// verifier loses it twice as fast, since only use can keep it true.
pub fn decayed(m: &mut Memory, decay: f64) -> String {
    let factor = if m.verifier.is_some() {
        decay
    } else {
        decay * decay
    };
    m.weight *= factor;
    format!("decay x{}", round2(factor))
}

/// After sleep judged one of its surfacings.
pub fn judged(m: &mut Memory, judgment: &str) -> Option<String> {
    match judgment {
        "used" => {
            m.weight = (m.weight + USED_BOOST).min(1.0);
            if m.state == "probation" {
                m.state = "active".into();
            }
            Some("judged used".into())
        }
        "wrong" => {
            m.state = "stale".into();
            Some("judged wrong".into())
        }
        _ => None,
    }
}

/// Archives a live memory whose weight fell below the floor.
pub fn archive_if_weak(m: &mut Memory) -> Option<String> {
    (is_live(&m.state) && m.weight < ARCHIVE_BELOW).then(|| {
        m.state = "archived".into();
        format!("archived: weight below {ARCHIVE_BELOW}")
    })
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem(weight: f64, state: &str, verifier: bool) -> Memory {
        Memory {
            id: "m-1".into(),
            weight,
            state: state.into(),
            verifier: verifier.then(|| "exists:a.rs".to_string()),
            ..Memory::default()
        }
    }

    #[test]
    fn a_memory_without_a_verifier_decays_twice_as_fast() {
        let mut with = mem(1.0, "active", true);
        let mut without = mem(1.0, "active", false);
        assert_eq!(decayed(&mut with, 0.85), "decay x0.85");
        assert_eq!(decayed(&mut without, 0.85), "decay x0.72");
        assert!((with.weight - 0.85).abs() < 1e-9);
        assert!((without.weight - 0.7225).abs() < 1e-9);
    }

    #[test]
    fn passes_confirm_and_space_out_failures_mark_stale() {
        let mut m = mem(0.3, "probation", true);
        assert!(verify_due(&m, 100));
        assert_eq!(verified(&mut m, true, 0), "verifier passed");
        assert_eq!(m.state, "active");
        assert!((m.weight - 0.35).abs() < 1e-9);
        assert_eq!(m.verify_interval_days, Some(2));
        assert_eq!(m.next_verify_at, Some(2 * DAY));
        assert!(!verify_due(&m, DAY));
        assert!(verify_due(&m, 2 * DAY));
        for _ in 0..10 {
            verified(&mut m, true, 0);
        }
        assert_eq!(m.verify_interval_days, Some(MAX_INTERVAL_DAYS));
        assert!(m.weight <= 1.0);
        assert_eq!(verified(&mut m, false, 0), "verifier failed");
        assert_eq!(m.state, "stale");
        assert_eq!(m.verify_interval_days, Some(1));
        // A pass does not revive a stale memory.
        verified(&mut m, true, 0);
        assert_eq!(m.state, "stale");
        assert!(!verify_due(&mem(1.0, "archived", true), 0));
        assert!(!verify_due(&mem(1.0, "active", false), 0));
    }

    #[test]
    fn judgments_strengthen_or_weaken() {
        let mut m = mem(0.3, "probation", false);
        assert_eq!(judged(&mut m, "used").as_deref(), Some("judged used"));
        assert_eq!(m.state, "active");
        assert!((m.weight - 0.6).abs() < 1e-9);
        assert_eq!(judged(&mut m, "ignored"), None);
        assert_eq!(judged(&mut m, "wrong").as_deref(), Some("judged wrong"));
        assert_eq!(m.state, "stale");
        let mut full = mem(0.9, "active", false);
        judged(&mut full, "used");
        assert_eq!(full.weight, 1.0);
    }

    #[test]
    fn weak_live_memories_are_archived() {
        let mut m = mem(0.09, "stale", false);
        assert!(archive_if_weak(&mut m).is_some());
        assert_eq!(m.state, "archived");
        assert!(archive_if_weak(&mut mem(0.1, "active", false)).is_none());
        assert!(archive_if_weak(&mut mem(0.01, "rejected", false)).is_none());
    }

    #[test]
    fn an_unused_sleep_memory_without_a_verifier_lasts_four_sleeps() {
        let mut m = mem(0.3, "probation", false);
        let mut sleeps = 0;
        while archive_if_weak(&mut m).is_none() {
            decayed(&mut m, 0.85);
            sleeps += 1;
        }
        assert_eq!(sleeps, 4);
    }
}
