use bitflags::bitflags;
use serde::{Deserialize, Serialize};

bitflags! {
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
    pub struct PauseReasons: u32 {
        const OPERATOR = 1 << 0;
        const PLAYER_CONTROL = 1 << 1;
        const SAFETY = 1 << 2;
        const STARTUP_GATE = 1 << 3;
        const HANDOFF = 1 << 4;
        const SHUTDOWN = 1 << 5;
    }
}

impl PauseReasons {
    pub fn runnable(self) -> bool {
        self.is_empty()
    }

    /// Apply a reason-scoped update. In a contradictory update the asserted
    /// pause takes precedence; an ambiguous request must not resume work.
    /// Reasons outside these two masks are unchanged.
    pub fn apply_update(&mut self, set: Self, clear: Self) {
        self.remove(clear);
        self.insert(set);
    }
}

#[cfg(test)]
mod tests {
    use super::PauseReasons as P;

    #[test]
    fn operator_resume_preserves_independent_control_and_safety_pauses() {
        let others = P::PLAYER_CONTROL | P::SAFETY | P::STARTUP_GATE | P::HANDOFF | P::SHUTDOWN;
        let mut reasons = P::OPERATOR | others;
        reasons.apply_update(P::empty(), P::OPERATOR);
        assert_eq!(reasons, others);
        assert!(!reasons.runnable());
    }

    #[test]
    fn contradictory_update_keeps_every_asserted_pause() {
        for reason in P::all().iter() {
            let mut reasons = P::empty();
            reasons.apply_update(reason, reason);
            assert_eq!(reasons, reason);
            assert!(!reasons.runnable());
        }
    }

    #[test]
    fn scoped_updates_are_idempotent_and_runnable_requires_no_pause() {
        let mut reasons = P::PLAYER_CONTROL;
        for _ in 0..2 {
            reasons.apply_update(P::OPERATOR, P::empty());
            assert_eq!(reasons, P::PLAYER_CONTROL | P::OPERATOR);
        }
        reasons.apply_update(P::empty(), P::PLAYER_CONTROL);
        assert!(!reasons.runnable());
        reasons.apply_update(P::empty(), P::OPERATOR);
        assert!(reasons.runnable());
    }
}
