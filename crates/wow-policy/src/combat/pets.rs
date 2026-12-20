use wow_domain::{EntityId, WorldPosition};
use wow_state::{Snapshot, entities::EntityKind};
#[derive(Clone, Debug, Default)]
pub struct PetState {
    pub pet: Option<EntityId>,
    pub target: Option<EntityId>,
}
pub fn grants_encounter_authority(_: &PetState) -> bool {
    false
}

/// A known pet bar, observed living unit, and matching same-floor position are
/// required for optional pet movement. No vehicle or generic summon qualifies.
pub(super) fn confirmed_same_floor_pet(
    snapshot: &Snapshot,
    player: EntityId,
    position: WorldPosition,
    pet: EntityId,
) -> bool {
    let state = &snapshot.state;
    pet != player
        && state.control.mover != Some(pet)
        && state.pet.control_known
        && state.pet.guid == Some(pet)
        && state.entities.0.get(&pet).is_some_and(|entity| {
            entity.kind == EntityKind::Unit
                && entity.summoned_by.is_none_or(|owner| owner == player)
                && entity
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
    let map = snapshot.state.position.player?.map;
    // The ordinary NPC-defense selector intentionally excludes PvP players.
    // A confirmed hostile player attacking either the owner or pet still
    // makes it unsafe for this optional action to interrupt the pet.
    if entities.values().any(|entity| {
        entity.kind == EntityKind::Player
            && entity.hostile
            && !entity.is_dead()
            && (entity.target == Some(owner) || entity.target == Some(pet))
            && entity.position.is_some_and(|position| position.map == map)
    }) {
        return None;
    }
    let toward_pet = entities.get(attacker)?.target == Some(pet);
    let pet_engaged = entities.get(&pet)?.target == Some(*attacker);
    (toward_pet && pet_engaged).then_some(pet)
}
