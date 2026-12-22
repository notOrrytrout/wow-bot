use serde::{Deserialize, Serialize};
use wow_domain::{EntityId, time::Millis};

/// The four owner-only summon slots in the Wrath totem creation packet.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[repr(u8)]
pub enum TotemSlot {
    Fire = 0,
    Earth = 1,
    Water = 2,
    Air = 3,
}

impl TotemSlot {
    pub fn from_wire(index: u8) -> Option<Self> {
        match index {
            0 => Some(Self::Fire),
            1 => Some(Self::Earth),
            2 => Some(Self::Water),
            3 => Some(Self::Air),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OwnedTotem {
    pub slot: TotemSlot,
    pub guid: EntityId,
    pub spell: u32,
    pub observed_at: Millis,
    pub expires_at: Millis,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TotemState {
    slots: [Option<OwnedTotem>; 4],
    #[serde(default)]
    vacant: [bool; 4],
    #[serde(default)]
    slot_revision: [u64; 4],
}

impl TotemState {
    /// Returns unexpired creation evidence, not a guarantee that a totem
    /// remains in range. No evidence is not proof that a slot is empty.
    pub fn observed_active_at(&self, slot: TotemSlot, now: Millis) -> Option<&OwnedTotem> {
        self.slots[slot as usize]
            .as_ref()
            .filter(|totem| totem.observed_at <= now && now < totem.expires_at)
    }

    /// Null means occupied or unknown. An observed expiry is usable, but a
    /// missing create packet (for example after reconnecting) is not.
    pub fn vacant_revision_at(&self, slot: TotemSlot, now: Millis) -> Option<u64> {
        let index = slot as usize;
        (self.vacant[index] || self.slots[index].is_some_and(|totem| now >= totem.expires_at))
            .then_some(self.slot_revision[index])
    }

    pub(crate) fn record(&mut self, totem: OwnedTotem) -> bool {
        if totem.guid.0 == 0 || totem.spell == 0 || totem.expires_at <= totem.observed_at {
            return false;
        }
        let index = totem.slot as usize;
        let slot = &mut self.slots[index];
        if slot.is_some_and(|previous| {
            previous.guid == totem.guid || previous.observed_at > totem.observed_at
        }) {
            return false;
        }
        *slot = Some(totem);
        self.vacant[index] = false;
        self.slot_revision[index] = self.slot_revision[index].wrapping_add(1);
        true
    }

    pub(crate) fn retire(&mut self, guid: EntityId) -> bool {
        let mut changed = false;
        for index in 0..self.slots.len() {
            if self.slots[index].is_some_and(|totem| totem.guid == guid) {
                self.slots[index] = None;
                self.vacant[index] = true;
                self.slot_revision[index] = self.slot_revision[index].wrapping_add(1);
                changed = true;
            }
        }
        changed
    }

    /// Only call for a new stock all-slots-clear event; each event
    /// authorizes a fresh decision even if the last record was already empty.
    pub(crate) fn confirm_all_vacant(&mut self) {
        self.slots.fill(None);
        self.vacant.fill(true);
        for revision in &mut self.slot_revision {
            *revision = revision.wrapping_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AuthoritativeState, ProtocolObservation, reduce};
    use wow_domain::WorldPosition;

    const OWNER: EntityId = EntityId(10);
    const OTHER: EntityId = EntityId(20);
    const FIRST: EntityId = EntityId(100);
    const SECOND: EntityId = EntityId(200);

    #[test]
    fn only_local_successful_recall_establishes_all_slots_empty() {
        let mut state = AuthoritativeState::default();
        enter(&mut state);
        state.capabilities.class_id = Some(7);
        reduce(
            &mut state,
            ProtocolObservation::CastFinished {
                caster: OTHER,
                spell: 36936,
            },
        );
        assert_eq!(
            state.totems.vacant_revision_at(TotemSlot::Fire, Millis(10)),
            None
        );
        reduce(
            &mut state,
            ProtocolObservation::CastFinished {
                caster: OWNER,
                spell: 36936,
            },
        );
        assert!(
            state
                .totems
                .vacant_revision_at(TotemSlot::Fire, Millis(10))
                .is_some()
        );
        assert!(
            state
                .totems
                .vacant_revision_at(TotemSlot::Water, Millis(10))
                .is_some()
        );
    }

    #[test]
    fn confirmed_cross_map_transfer_allows_empty_slots_but_login_does_not() {
        let mut state = AuthoritativeState::default();
        reduce(
            &mut state,
            ProtocolObservation::EnteredWorld {
                character_guid: OWNER.0,
                position: Some(WorldPosition::default()),
            },
        );
        assert_eq!(
            state.totems.vacant_revision_at(TotemSlot::Fire, Millis(10)),
            None
        );
        reduce(
            &mut state,
            ProtocolObservation::WorldChanged {
                character_guid: OWNER.0,
                position: WorldPosition::default(),
            },
        );
        assert_eq!(
            state.totems.vacant_revision_at(TotemSlot::Fire, Millis(10)),
            None
        );
        reduce(
            &mut state,
            ProtocolObservation::WorldChanged {
                character_guid: OWNER.0,
                position: WorldPosition {
                    map: 1,
                    ..Default::default()
                },
            },
        );
        assert!(
            state
                .totems
                .vacant_revision_at(TotemSlot::Fire, Millis(10))
                .is_some()
        );
        reduce(
            &mut state,
            ProtocolObservation::EnteredWorld {
                character_guid: OWNER.0,
                position: Some(WorldPosition {
                    map: 1,
                    ..Default::default()
                }),
            },
        );
        assert_eq!(
            state.totems.vacant_revision_at(TotemSlot::Fire, Millis(10)),
            None
        );
    }

    fn creation(owner: EntityId, guid: EntityId, at: u64) -> ProtocolObservation {
        ProtocolObservation::OwnedTotemCreated {
            owner,
            totem: OwnedTotem {
                slot: TotemSlot::Fire,
                guid,
                spell: 3599,
                observed_at: Millis(at),
                expires_at: Millis(at + 2000),
            },
        }
    }

    fn enter(state: &mut AuthoritativeState) {
        reduce(
            state,
            ProtocolObservation::EnteredWorld {
                character_guid: OWNER.0,
                position: None,
            },
        );
    }

    fn active_guid(state: &AuthoritativeState, at: u64) -> Option<EntityId> {
        state
            .totems
            .observed_active_at(TotemSlot::Fire, Millis(at))
            .map(|totem| totem.guid)
    }

    #[test]
    fn totem_creation_requires_local_world_owner_and_expires_without_an_entity() {
        let mut state = AuthoritativeState::default();
        reduce(&mut state, creation(OWNER, FIRST, 500));
        assert_eq!(active_guid(&state, 500), None);
        enter(&mut state);
        reduce(&mut state, creation(OTHER, FIRST, 500));
        reduce(&mut state, creation(OWNER, OWNER, 500));
        assert_eq!(active_guid(&state, 500), None);
        reduce(&mut state, creation(OWNER, FIRST, 500));
        assert_eq!(active_guid(&state, 499), None);
        assert_eq!(active_guid(&state, 500), Some(FIRST));
        // A repeated observation cannot extend the summon duration.
        reduce(&mut state, creation(OWNER, FIRST, 600));
        assert_eq!(active_guid(&state, 2499), Some(FIRST));
        assert_eq!(active_guid(&state, 2500), None);
    }

    #[test]
    fn totem_replacement_survives_old_cancellation_and_visibility_loss() {
        let mut state = AuthoritativeState::default();
        enter(&mut state);
        reduce(&mut state, creation(OWNER, FIRST, 500));
        reduce(&mut state, creation(OWNER, SECOND, 700));
        reduce(
            &mut state,
            ProtocolObservation::AutoRepeatCancelled {
                owner: OWNER,
                unit: FIRST,
            },
        );
        reduce(
            &mut state,
            ProtocolObservation::AutoRepeatCancelled {
                owner: OTHER,
                unit: SECOND,
            },
        );
        reduce(
            &mut state,
            ProtocolObservation::AutoRepeatCancelled {
                owner: OWNER,
                unit: OWNER,
            },
        );
        reduce(
            &mut state,
            ProtocolObservation::EntityRemoved { entity: SECOND },
        );
        assert_eq!(active_guid(&state, 700), Some(SECOND));
        reduce(
            &mut state,
            ProtocolObservation::AutoRepeatCancelled {
                owner: OWNER,
                unit: SECOND,
            },
        );
        assert_eq!(active_guid(&state, 700), None);
    }

    #[test]
    fn totem_evidence_clears_on_death_world_change_and_logout() {
        let mut state = AuthoritativeState::default();
        enter(&mut state);
        reduce(&mut state, creation(OWNER, FIRST, 500));
        reduce(
            &mut state,
            ProtocolObservation::EntityUpsert {
                entity: crate::entities::EntityState {
                    id: FIRST,
                    health: Some((0, 20)),
                    ..Default::default()
                },
            },
        );
        assert_eq!(active_guid(&state, 600), None);
        reduce(&mut state, creation(OWNER, SECOND, 650));
        reduce(
            &mut state,
            ProtocolObservation::WorldChanged {
                character_guid: OWNER.0,
                position: WorldPosition::default(),
            },
        );
        assert_eq!(active_guid(&state, 700), None);
        reduce(&mut state, creation(OWNER, FIRST, 800));
        reduce(&mut state, ProtocolObservation::LeftWorld);
        assert_eq!(active_guid(&state, 800), None);
    }
}
