//! Retain bounded combat choices and cast evidence separately from transport.
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use wow_domain::{ActionId, EntityId, time::Millis};
use wow_policy::combat::selector::{CombatAction, rotation_evidence};
use wow_state::{AuthoritativeState, ProtocolObservation, Snapshot, totems::TotemSlot};

/// Use only confirmed slot events still within their observed duration.
pub(super) fn observed_totems(state: &AuthoritativeState, now: Millis) -> Option<Value> {
    if !state.session.in_world || state.capabilities.class_id != Some(7) {
        return None;
    }
    let slot = |slot| state.totems.observed_active_at(slot, now);
    let confirmed_vacant = [
        ("fire", TotemSlot::Fire),
        ("earth", TotemSlot::Earth),
        ("water", TotemSlot::Water),
        ("air", TotemSlot::Air),
    ]
    .into_iter()
    .filter_map(|(name, slot)| state.totems.vacant_revision_at(slot, now).map(|_| name))
    .collect::<Vec<_>>();
    Some(json!({
        "source": "server_totem_created",
        "last_confirmed_vacant": confirmed_vacant,
        "fire": slot(TotemSlot::Fire),
        "earth": slot(TotemSlot::Earth),
        "water": slot(TotemSlot::Water),
        "air": slot(TotemSlot::Air),
    }))
}

const CAST_EVIDENCE_WINDOW: Duration = Duration::from_secs(15);

#[derive(Default)]
pub(super) struct CombatEvidence {
    pub rotation: Option<Value>,
    pub target: Option<EntityId>,
    pub last_result: Option<Value>,
    pending: Option<PendingCast>,
}

struct PendingCast {
    id: ActionId,
    spell: u32,
    target: Option<EntityId>,
    sent_at: Instant,
    sent_unix_ms: u64,
}

impl CombatEvidence {
    pub fn record_selection(
        &mut self,
        snapshot: &Snapshot,
        target: EntityId,
        decision: &Result<CombatAction, &'static str>,
    ) {
        let mut value = json!(rotation_evidence(snapshot, target, decision));
        value["observed_unix_ms"] = json!(Millis::wall_clock_now().0);
        value["state_revision"] = json!(snapshot.state.revision);
        self.rotation = Some(value);
        self.target = Some(target);
    }

    pub fn record_cast(
        &mut self,
        id: ActionId,
        spell: u32,
        target: Option<EntityId>,
        now: Instant,
    ) {
        self.pending = Some(PendingCast {
            id,
            spell,
            target,
            sent_at: now,
            sent_unix_ms: Millis::wall_clock_now().0,
        });
    }

    pub fn clear_pending(&mut self) {
        self.pending = None;
    }

    pub fn pending(&self, now: Instant) -> Option<Value> {
        let p = self.pending.as_ref()?;
        let status = if now.saturating_duration_since(p.sent_at) > CAST_EVIDENCE_WINDOW {
            "confirmation_not_observed"
        } else {
            "queued_to_proxy"
        };
        Some(
            json!({"action_id":p.id,"spell":p.spell,"target":p.target,"status":status,"unix_ms":p.sent_unix_ms}),
        )
    }

    pub fn observe(
        &mut self,
        observation: &ProtocolObservation,
        player: Option<EntityId>,
        now: Instant,
    ) {
        let Some(p) = self.pending.as_ref() else {
            return;
        };
        if now.saturating_duration_since(p.sent_at) > CAST_EVIDENCE_WINDOW {
            return;
        }
        let (status, reason) = match observation {
            ProtocolObservation::CastFinished { caster, spell }
                if player == Some(*caster) && *spell == p.spell =>
            {
                ("server_finished", None)
            }
            ProtocolObservation::CastFailed {
                spell,
                reason,
                target,
            } if *spell == p.spell && (target.is_none() || *target == p.target) => {
                ("server_rejected", Some(*reason))
            }
            _ => return,
        };
        self.last_result = Some(json!({
            "action_id":p.id,"spell":p.spell,"target":p.target,"status":status,
            "reason":reason,"unix_ms":Millis::wall_clock_now().0,
            "correlation":"same_spell_on_current_player_after_proxy_queue",
        }));
        self.pending = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_totems_show_only_current_creation_evidence() {
        use wow_state::{reduce, totems::OwnedTotem};
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.capabilities.class_id = Some(7);
        let before = observed_totems(&state, Millis(100)).unwrap();
        assert!(before["fire"].is_null());
        assert_eq!(before["last_confirmed_vacant"], json!([]));
        reduce(
            &mut state,
            ProtocolObservation::OwnedTotemCreated {
                owner: EntityId(1),
                totem: OwnedTotem {
                    slot: TotemSlot::Fire,
                    guid: EntityId(2),
                    spell: 3599,
                    observed_at: Millis(100),
                    expires_at: Millis(200),
                },
            },
        );
        assert_eq!(
            observed_totems(&state, Millis(199)).unwrap()["fire"]["spell"],
            3599
        );
        let expired = observed_totems(&state, Millis(200)).unwrap();
        assert!(expired["fire"].is_null());
        assert_eq!(expired["last_confirmed_vacant"], json!(["fire"]));
        state.session.in_world = false;
        assert!(observed_totems(&state, Millis(199)).is_none());
    }

    #[test]
    fn unrelated_casts_or_manual_takeovers_do_not_confirm_queued_combat() {
        let now = Instant::now();
        let player = EntityId(1);
        let mut evidence = CombatEvidence::default();
        evidence.record_cast(ActionId(1), 78, Some(EntityId(2)), now);
        evidence.observe(
            &ProtocolObservation::CastFinished {
                caster: EntityId(2),
                spell: 78,
            },
            Some(player),
            now,
        );
        assert!(evidence.last_result.is_none());
        evidence.observe(
            &ProtocolObservation::CastFinished {
                caster: player,
                spell: 78,
            },
            Some(player),
            now,
        );
        assert_eq!(
            evidence.last_result.as_ref().unwrap()["status"],
            "server_finished"
        );
        evidence.record_cast(ActionId(2), 78, Some(EntityId(2)), now);
        evidence.clear_pending();
        evidence.observe(
            &ProtocolObservation::CastFinished {
                caster: player,
                spell: 78,
            },
            Some(player),
            now,
        );
        assert_eq!(evidence.last_result.as_ref().unwrap()["action_id"], 1);
    }
}
