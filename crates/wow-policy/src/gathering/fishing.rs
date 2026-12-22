use wow_domain::{EntityId, WorldPosition, distance::Yards, fishing};
use wow_state::{
    Snapshot,
    entities::{EntityKind, EntityState},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FishingStage {
    EquipPole,
    Cast,
    WaitBobber,
    UseBobber,
    Loot,
    Done,
}

#[derive(Clone, Debug)]
pub struct FishingAttempt {
    pub cast_generation: u64,
    pub player: EntityId,
    pub bobber: Option<EntityId>,
    pub stage: FishingStage,
}

impl FishingAttempt {
    pub fn accepts_bobber(&self, observed_cast_generation: u64, owner: EntityId) -> bool {
        observed_cast_generation == self.cast_generation
            && owner == self.player
            && self.stage == FishingStage::WaitBobber
    }
}

/// A new fishing cast needs a known stationary character and an equipped pole.
/// The realm still validates the spell and decides whether water is fishable.
pub fn stationary_angling_player(snapshot: &Snapshot) -> Option<(EntityId, WorldPosition)> {
    let state = &snapshot.state;
    let owner = state
        .session
        .character_guid
        .filter(|guid| *guid != 0)
        .map(EntityId)?;
    let position = state.position.player.filter(|p| p.point.is_finite())?;
    let player = state.entities.0.get(&owner)?;
    (state.session.in_world
        && state.capabilities.can_fish
        && state.capabilities.spells.contains(&fishing::SPELL_ID)
        && !state.position.moving
        && state.control.mover.is_none()
        && state.transport.attached != Some(true)
        && player.health.is_some_and(|(health, _)| health > 0)
        && player.in_combat() == Some(false)
        && player.mounted() == Some(false)
        && player.shapeshift_form == Some(0))
    .then_some((owner, position))
}

pub fn has_equipped_pole(snapshot: &Snapshot) -> bool {
    let inventory = &snapshot.state.inventory;
    inventory.equipment_slots_authoritative
        && inventory
            .equipped_items
            .get(&15)
            .and_then(|item| inventory.item_metadata.get(item))
            .is_some_and(|template| template.item_class == 2 && template.subclass == 20)
}

pub fn can_start_cast(snapshot: &Snapshot, owner: EntityId) -> bool {
    let now = wow_domain::time::Millis::wall_clock_now().0;
    has_equipped_pole(snapshot)
        && snapshot
            .state
            .active_casts
            .get(&owner)
            .is_none_or(|cast| cast.ends_at_ms <= now)
}

pub fn is_fishing_bobber(entity: &EntityState) -> bool {
    entity.id.0 != 0
        && entity.kind == EntityKind::GameObject
        && entity.entry == fishing::BOBBER_ENTRY
}

pub fn is_owned_bobber(entity: &EntityState, owner: EntityId) -> bool {
    is_fishing_bobber(entity) && entity.summoned_by == Some(owner)
}

pub fn ready_owned_bobber(entity: &EntityState, owner: EntityId, from: WorldPosition) -> bool {
    is_owned_bobber(entity, owner)
        && entity.interactable
        && entity.position.is_some_and(|position| {
            Yards::between_world(from, position).is_some_and(|distance| distance.0 <= 30.0)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::Vec3;

    #[test]
    fn ready_bobber_requires_observed_owner_and_inclusive_same_map_range() {
        let owner = EntityId(7);
        let from = WorldPosition::default();
        let at = |map, z| WorldPosition {
            map,
            point: Vec3::new(0.0, 0.0, z),
            ..from
        };
        let mut bobber = EntityState {
            id: EntityId(9),
            entry: fishing::BOBBER_ENTRY,
            kind: EntityKind::GameObject,
            summoned_by: Some(owner),
            interactable: true,
            ..Default::default()
        };
        for (position, expected) in [
            (Some(at(from.map, 30.0)), true),
            (Some(at(from.map, 30.1)), false),
            (Some(at(from.map + 1, 0.0)), false),
            (Some(at(from.map, f32::NAN)), false),
            (None, false),
        ] {
            bobber.position = position;
            assert_eq!(ready_owned_bobber(&bobber, owner, from), expected);
        }
        bobber.position = Some(from);
        bobber.summoned_by = None;
        assert!(!ready_owned_bobber(&bobber, owner, from));
    }
}
