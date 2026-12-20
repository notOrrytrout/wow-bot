use wow_domain::{EntityId, gathering::*};
use wow_infra::world_knowledge::{GatheringKind, embedded_azerothcore_catalog};
use wow_navigation::LocomotionMode;
use wow_state::{Snapshot, entities::EntityKind};

/// As in stock OpenLock, the node's lock type and required skill are
/// determined by its template, not the display name or an arbitrary click.
pub fn observed_resource_spell(snapshot: &Snapshot, target: EntityId) -> Option<u32> {
    let state = &snapshot.state;
    let object = state.entities.0.get(&target)?;
    let position = state.position.player?;
    let destination = object.position?;
    if target.0 == 0
        || object.kind != EntityKind::GameObject
        || !object.resource_node_ready
        || !state.professions.known
        || !position.point.is_finite()
        || !destination.point.is_finite()
        || position.map != destination.map
    {
        return None;
    }
    let node = embedded_azerothcore_catalog()
        .world()
        .gather_nodes
        .iter()
        .find(|node| node.entry_id == object.entry)?;
    let (skill, spells) = match node.kind {
        GatheringKind::Mining => {
            if !has_observed_tool(snapshot, MINING_PICK) {
                return None;
            }
            (MINING_SKILL, MINING_SPELLS)
        }
        GatheringKind::Herbalism => (HERBALISM_SKILL, HERBALISM_SPELLS),
        GatheringKind::Fishing => return None,
    };
    let skill = u32::from(state.professions.skill(skill));
    (skill != 0 && skill >= node.required_skill)
        .then(|| {
            spells
                .iter()
                .copied()
                .find(|spell| state.capabilities.spells.contains(spell))
        })
        .flatten()
}

pub fn ready_to_gather(snapshot: &Snapshot, target: EntityId, spell: u32) -> bool {
    safe_to_gather(snapshot) && observed_resource_spell(snapshot, target) == Some(spell)
}

pub(super) fn has_observed_tool(snapshot: &Snapshot, tool: u32) -> bool {
    has_observed_tool_where(snapshot, |item| item == tool)
}

pub(super) fn has_observed_tool_where(snapshot: &Snapshot, matches: impl Fn(u32) -> bool) -> bool {
    let inventory = &snapshot.state.inventory;
    (inventory.instances_authoritative
        && inventory
            .instances
            .values()
            .any(|stack| stack.count > 0 && matches(stack.item)))
        || (inventory.equipment_slots_authoritative
            && inventory.equipped_items.values().copied().any(matches))
}

pub(super) fn safe_to_gather(snapshot: &Snapshot) -> bool {
    let state = &snapshot.state;
    let Some(player) = state
        .session
        .character_guid
        .map(EntityId)
        .filter(|id| id.0 != 0)
    else {
        return false;
    };
    let Some(entity) = state.entities.0.get(&player) else {
        return false;
    };
    let mode = LocomotionMode::from_server_flags(false, state.position.flags);
    state.session.in_world
        && state.control.mover.is_none()
        && state.transport.attached != Some(true)
        && mode == LocomotionMode::Ground
        && !mode.blocks_ground_steps(state.position.flags)
        && !state.position.moving
        && state.inventory.current_loot.is_none()
        && entity.health.is_some_and(|(health, _)| health > 0)
        && entity.in_combat() == Some(false)
        && entity.mounted() == Some(false)
        && entity.shapeshift_form == Some(0)
        && !state
            .auras
            .has_any(player, &[wow_state::life::GHOST_AURA_SPELL_ID])
        && !state.active_casts.contains_key(&player)
        && crate::combat::engagement::attackers(snapshot).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::{Vec3, WorldPosition};
    use wow_state::{AuthoritativeState, entities::EntityState, inventory::InventoryItemInstance};

    #[test]
    fn copper_requires_observed_skill_known_open_lock_and_authoritative_pick() {
        let mut state = AuthoritativeState::default();
        let point = WorldPosition {
            map: 0,
            point: Vec3::new(10., 11., 12.),
            orientation: 0.,
        };
        let node = EntityId(123);
        let pick = EntityId(321);
        state.position.player = Some(point);
        state.entities.0.insert(
            node,
            EntityState {
                id: node,
                entry: 1731,
                kind: EntityKind::GameObject,
                position: Some(point),
                resource_node_ready: true,
                ..Default::default()
            },
        );
        state.professions.known = true;
        state.professions.skills.insert(MINING_SKILL, (75, 75));
        state.capabilities.spells.insert(2575);
        state.inventory.instances.insert(
            pick,
            InventoryItemInstance {
                item: MINING_PICK,
                guid: pick,
                backpack_slot: 23,
                count: 1,
            },
        );
        let choose = |state: &AuthoritativeState| {
            observed_resource_spell(&Snapshot::from_state(state), node)
        };
        assert_eq!(choose(&state), None, "unconfirmed backpack inventory");
        state.inventory.instances_authoritative = true;
        assert_eq!(choose(&state), Some(2575));
        state.capabilities.spells.clear();
        state.capabilities.spells.insert(2580);
        assert_eq!(choose(&state), None, "tracking does not open a lock");
        state.capabilities.spells.insert(2575);
        state.professions.skills.insert(MINING_SKILL, (0, 75));
        assert_eq!(
            choose(&state),
            None,
            "training does not imply current skill"
        );
        state.professions.skills.insert(MINING_SKILL, (75, 75));
        state.entities.0.get_mut(&node).unwrap().resource_node_ready = false;
        assert_eq!(
            choose(&state),
            None,
            "entity visibility alone is insufficient"
        );
    }
}
