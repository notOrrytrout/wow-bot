//! Stock Warrior next-main-hand-swing queue; transport is not execution.
use serde_json::{Value, json};
use std::time::Instant;
use wow_domain::{ActionId, EntityId, time::Millis};
use wow_state::ProtocolObservation;

use super::combat_evidence::{
    FailureTarget, ObservedCast, matching_cast_observation, within_cast_evidence_window,
};

#[derive(Default)]
pub(super) struct WarriorNextSwing {
    pending: Option<PendingSwing>,
    last_result: Option<Value>,
}

struct PendingSwing {
    action: ActionId,
    caster: EntityId,
    spell: u32,
    requested_target: EntityId,
    queued_at: Instant,
    queued_unix_ms: u64,
    proxy_accepted: bool,
    saw_combat: bool,
}

impl PendingSwing {
    fn report(&self, status: &str) -> Value {
        json!({
            "action_id": self.action,
            "caster": self.caster,
            "spell": self.spell,
            "requested_target": self.requested_target,
            "status": status,
            "queued_unix_ms": self.queued_unix_ms,
        })
    }
}

impl WarriorNextSwing {
    pub(super) fn record(
        &mut self,
        action: ActionId,
        caster: EntityId,
        spell: u32,
        target: EntityId,
        in_combat: bool,
        now: Instant,
    ) {
        self.pending = Some(PendingSwing {
            action,
            caster,
            spell,
            requested_target: target,
            queued_at: now,
            queued_unix_ms: Millis::wall_clock_now().0,
            proxy_accepted: false,
            saw_combat: in_combat,
        });
    }

    pub(super) fn blocks_another_queue(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn observe(&mut self, observation: &ProtocolObservation, now: Instant) {
        if matches!(
            observation,
            ProtocolObservation::EnteredWorld { .. }
                | ProtocolObservation::WorldChanged { .. }
                | ProtocolObservation::LeftWorld
        ) {
            *self = Self::default();
            return;
        }
        let Some(swing) = self.pending.as_mut() else {
            return;
        };
        if let ProtocolObservation::EntityUpsert { entity } = observation
            && entity.id == swing.caster
        {
            if entity.is_dead() {
                self.finish("caster_died_unconfirmed", None);
            } else {
                match entity.in_combat() {
                    Some(true) => swing.saw_combat = true,
                    Some(false) if swing.saw_combat => {
                        self.finish("combat_ended_unconfirmed", None);
                    }
                    _ => {}
                }
            }
            return;
        }
        // Silence is not proof of a free queue. Stop attributing late
        // unkeyed cast events but leave ordinary attacks and spells usable.
        if !within_cast_evidence_window(swing.queued_at, now) {
            return;
        }
        match matching_cast_observation(
            observation,
            Some(swing.caster),
            swing.spell,
            Some(swing.requested_target),
            FailureTarget::RequireRequested,
        ) {
            Some(ObservedCast::Finished) => {
                // Stock spell-go is emitted during execution of the next
                // main-hand attack. The projection has no actual target,
                // hit result or cast counter, so don't claim any of those.
                self.finish("matching_swing_cast_observed", None);
            }
            Some(ObservedCast::Failed(reason)) => {
                self.finish("matching_cast_failure_observed", Some(reason));
            }
            None => {}
        }
    }

    pub(super) fn transport_result(&mut self, action: ActionId, accepted: bool, now: Instant) {
        let Some(swing) = self.pending.as_mut().filter(|swing| swing.action == action) else {
            return;
        };
        if accepted {
            if within_cast_evidence_window(swing.queued_at, now) {
                swing.proxy_accepted = true;
            }
        } else {
            // Transport rejection has the exact action ID and certifies
            // the proxy did not dispatch the request; it is not a swing.
            self.finish("proxy_rejected", None);
        }
    }

    fn finish(&mut self, status: &str, reason: Option<u8>) {
        if let Some(swing) = self.pending.take() {
            let mut detail = swing.report(status);
            detail["reason"] = json!(reason);
            detail["observed_unix_ms"] = json!(Millis::wall_clock_now().0);
            self.last_result = Some(detail);
        }
    }

    pub(super) fn report(&self, now: Instant) -> Option<Value> {
        if self.pending.is_none() && self.last_result.is_none() {
            return None;
        }
        let pending = self.pending.as_ref().map(|swing| {
            let status = if !within_cast_evidence_window(swing.queued_at, now) {
                "confirmation_not_observed"
            } else if swing.proxy_accepted {
                "proxy_accepted_awaiting_swing"
            } else {
                "queued_to_proxy"
            };
            swing.report(status)
        });
        Some(json!({"pending": pending, "last_result": self.last_result}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use wow_state::entities::EntityState;

    const PLAYER: EntityId = EntityId(1);
    const TARGET: EntityId = EntityId(9);
    const FIRST: ActionId = ActionId(4);
    const STRIKE: u32 = 284;

    fn start(now: Instant, in_combat: bool) -> WarriorNextSwing {
        let mut tracker = WarriorNextSwing::default();
        tracker.record(FIRST, PLAYER, STRIKE, TARGET, in_combat, now);
        tracker
    }

    fn cast(caster: EntityId, spell: u32) -> ProtocolObservation {
        ProtocolObservation::CastFinished { caster, spell }
    }

    #[test]
    fn next_swing_matches_rank_and_caster_not_transport_start_or_unrelated_cast() {
        let now = Instant::now();
        let mut tracker = start(now, true);
        tracker.transport_result(ActionId(77), false, now);
        assert_eq!(
            tracker.report(now).unwrap()["pending"]["status"],
            "queued_to_proxy"
        );
        tracker.transport_result(FIRST, true, now);
        for observation in [
            ProtocolObservation::CastStarted {
                caster: PLAYER,
                spell: STRIKE,
                started_at_ms: 1,
                ends_at_ms: 2,
            },
            cast(TARGET, STRIKE),
            cast(PLAYER, 78),
            cast(PLAYER, 6673),
        ] {
            tracker.observe(&observation, now);
        }
        let report = tracker.report(now).unwrap();
        assert!(report["last_result"].is_null());
        assert_eq!(report["pending"]["status"], "proxy_accepted_awaiting_swing");
        assert!(tracker.blocks_another_queue());
        tracker.observe(&cast(PLAYER, STRIKE), now);
        assert!(!tracker.blocks_another_queue());
        let report = tracker.report(now).unwrap();
        assert_eq!(
            report["last_result"]["status"],
            "matching_swing_cast_observed"
        );
        assert_eq!(report["last_result"]["requested_target"], TARGET.0);
        assert!(report["last_result"].get("actual_target").is_none());
    }

    #[test]
    fn next_swing_silence_does_not_retry_or_claim_a_late_unkeyed_result() {
        let now = Instant::now();
        let mut tracker = start(now, false);
        let late = now + Duration::from_secs(16);
        let update = |flags| ProtocolObservation::EntityUpsert {
            entity: EntityState {
                id: PLAYER,
                unit_flags: flags,
                ..Default::default()
            },
        };
        tracker.observe(&update(Some(0)), late);
        tracker.observe(&cast(PLAYER, STRIKE), late);
        assert!(tracker.blocks_another_queue());
        let report = tracker.report(late).unwrap();
        assert_eq!(report["pending"]["status"], "confirmation_not_observed");
        assert!(report["last_result"].is_null());

        tracker.observe(&update(Some(0x0008_0000)), late);
        tracker.observe(&update(None), late);
        assert!(tracker.blocks_another_queue());
        tracker.observe(&update(Some(0)), late);
        assert!(!tracker.blocks_another_queue());
        assert_eq!(
            tracker.report(late).unwrap()["last_result"]["status"],
            "combat_ended_unconfirmed"
        );
    }

    #[test]
    fn next_swing_distinguishes_cast_failure_transport_rejection_and_world_reset() {
        let now = Instant::now();
        let mut tracker = start(now, true);
        let failure = |target| ProtocolObservation::CastFailed {
            spell: STRIKE,
            reason: 4,
            target,
        };
        tracker.observe(&failure(None), now);
        tracker.observe(&failure(Some(EntityId(8))), now);
        assert!(tracker.blocks_another_queue());
        tracker.observe(&failure(Some(TARGET)), now);
        assert_eq!(
            tracker.report(now).unwrap()["last_result"]["status"],
            "matching_cast_failure_observed"
        );

        let mut tracker = start(now, true);
        tracker.transport_result(FIRST, false, now);
        tracker.observe(&cast(PLAYER, STRIKE), now);
        assert_eq!(
            tracker.report(now).unwrap()["last_result"]["status"],
            "proxy_rejected"
        );

        let mut tracker = start(now, true);
        tracker.observe(
            &ProtocolObservation::WorldChanged {
                character_guid: PLAYER.0,
                position: Default::default(),
            },
            now,
        );
        tracker.observe(&cast(PLAYER, STRIKE), now);
        assert!(tracker.report(now).is_none());
    }
}
