use wow_domain::{EntityId, WorldPosition};
use wow_state::{
    Snapshot,
    entities::{EntityKind, EntityState},
};
#[derive(Clone, Debug, Default)]
pub struct PetState {
    pub pet: Option<EntityId>,
    pub target: Option<EntityId>,
}
pub fn grants_encounter_authority(_: &PetState) -> bool {
    false
}

/// Resolve the owned Unit designated by the control bar, excluding vehicles
/// and foreign units. The caller must establish whether it needs living or
/// dead pet evidence.
pub(crate) fn observed_controlled_pet(
    snapshot: &Snapshot,
    player: EntityId,
    pet: EntityId,
) -> Option<&EntityState> {
    let state = &snapshot.state;
    if pet == player
        || state.control.mover == Some(pet)
        || !state.pet.control_known
        || state.pet.guid != Some(pet)
    {
        return None;
    }
    state.entities.0.get(&pet).filter(|entity| {
        entity.kind == EntityKind::Unit && entity.summoned_by.is_none_or(|owner| owner == player)
    })
}

/// Optional pet movement also requires confirmed living health and matching
/// same-floor position.
pub(super) fn confirmed_same_floor_pet(
    snapshot: &Snapshot,
    player: EntityId,
    position: WorldPosition,
    pet: EntityId,
) -> bool {
    observed_controlled_pet(snapshot, player, pet).is_some_and(|entity| {
        entity
            .health
            .is_some_and(|(current, max)| current > 0 && max >= current)
            && entity.position.is_some_and(|observed| {
                observed.map == position.map
                    && observed.point.is_finite()
                    && (observed.point.z - position.point.z).abs() <= 2.
            })
    })
}

pub fn pet_follow_is_ready(snapshot: &Snapshot, pet: EntityId) -> bool {
    let state = &snapshot.state;
    state.control.mover.is_none()
        && state.transport.attached != Some(true)
        && state
            .session
            .character_guid
            .map(EntityId)
            .zip(state.position.player)
            .is_some_and(|(owner, position)| {
                position.point.is_finite()
                    && !state
                        .auras
                        .has_any(owner, &[wow_state::life::GHOST_AURA_SPELL_ID])
                    && state.entities.0.get(&owner).is_some_and(|owner| {
                        owner
                            .health
                            .is_some_and(|(current, max)| current > 0 && max >= current)
                    })
                    && confirmed_same_floor_pet(snapshot, owner, position, pet)
            })
}

/// Retreat can drop the pet's attack only when it is fighting the sole
/// observed attacker, which is focused on the pet rather than its owner.
pub fn escape_recall_pet(snapshot: &Snapshot) -> Option<EntityId> {
    let pet = snapshot.state.pet.guid?;
    if !pet_follow_is_ready(snapshot, pet) {
        return None;
    }
    let attackers = super::engagement::attackers(snapshot);
    let [attacker] = attackers.as_slice() else {
        return None;
    };
    let entities = &snapshot.state.entities.0;
    let owner = snapshot.state.session.character_guid.map(EntityId)?;
    let pet_position = entities.get(&pet)?.position?;
    let attacker_entity = entities.get(attacker)?;
    // A target GUID can survive after the NPC's position stops being observed.
    // Require geometry for this optional recall, rather than relying on the
    // broader encounter detector's target-only fallback.
    if !attacker_entity.position.is_some_and(|position| {
        position.map == pet_position.map
            && position.point.is_finite()
            && (position.point.z - pet_position.point.z).abs() <= 2.
    }) {
        return None;
    }
    // The ordinary NPC-defense selector intentionally excludes PvP players.
    // A confirmed hostile player attacking either the owner or pet still
    // makes it unsafe for this optional action to interrupt the pet.
    if entities.values().any(|entity| {
        entity.kind == EntityKind::Player
            && entity.hostile
            && !entity.is_dead()
            && (entity.target == Some(owner) || entity.target == Some(pet))
            && entity
                .position
                .is_none_or(|position| position.map == pet_position.map)
    }) {
        return None;
    }
    let toward_pet = attacker_entity.target == Some(pet);
    let pet_engaged = entities.get(&pet)?.target == Some(*attacker);
    (toward_pet && pet_engaged).then_some(pet)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::Vec3;
    use wow_state::AuthoritativeState;

    const OWNER: EntityId = EntityId(1);
    const PET: EntityId = EntityId(2);
    const ATTACKER: EntityId = EntityId(3);

    fn position(map: u32, z: f32) -> WorldPosition {
        WorldPosition {
            map,
            point: Vec3::new(0., 0., z),
            orientation: 0.,
        }
    }

    fn retreat_snapshot() -> Snapshot {
        let mut state = AuthoritativeState::default();
        state.session.character_guid = Some(OWNER.0);
        state.position.player = Some(position(0, 0.));
        state.pet.control_known = true;
        state.pet.guid = Some(PET);
        for (id, kind, target, summoned_by) in [
            (OWNER, EntityKind::Player, None, None),
            (PET, EntityKind::Unit, Some(ATTACKER), Some(OWNER)),
            (ATTACKER, EntityKind::Unit, Some(PET), None),
        ] {
            state.entities.0.insert(
                id,
                EntityState {
                    id,
                    kind,
                    health: Some((10, 10)),
                    position: state.position.player,
                    target,
                    summoned_by,
                    ..Default::default()
                },
            );
        }
        Snapshot::from_state(&state)
    }

    #[test]
    fn retreat_recalls_only_with_attacker_geometry_on_the_pets_floor() {
        let snapshot = retreat_snapshot();
        assert_eq!(escape_recall_pet(&snapshot), Some(PET));

        for enemy_position in [
            None,
            Some(position(1, 0.)),
            Some(position(0, 3.)),
            Some(position(0, f32::NAN)),
        ] {
            let mut changed = snapshot.clone();
            changed
                .state
                .entities
                .0
                .get_mut(&ATTACKER)
                .unwrap()
                .position = enemy_position;
            assert_eq!(escape_recall_pet(&changed), None);
        }
    }

    #[test]
    fn retreat_does_not_recall_when_the_location_of_a_targeting_hostile_player_is_unknown() {
        let mut snapshot = retreat_snapshot();
        let id = EntityId(4);
        for victim in [OWNER, PET] {
            for (enemy_position, recall) in [
                (None, None),
                (Some(position(0, 0.)), None),
                (Some(position(1, 0.)), Some(PET)),
            ] {
                snapshot.state.entities.0.insert(
                    id,
                    EntityState {
                        id,
                        kind: EntityKind::Player,
                        health: Some((10, 10)),
                        hostile: true,
                        target: Some(victim),
                        position: enemy_position,
                        ..Default::default()
                    },
                );
                assert_eq!(escape_recall_pet(&snapshot), recall);
            }
        }
    }
}
