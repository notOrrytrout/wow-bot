use super::{crafting::tool_category_skill, targets::stock_node};
use wow_domain::{EntityId, distance::Yards, gathering::*};
use wow_infra::world_knowledge::{GatherNode, GatheringKind};
use wow_navigation::LocomotionMode;
use wow_state::{
    Snapshot,
    entities::{EntityKind, EntityState},
};

/// A static hint can be used for search only when the player can actually
/// use this known lock's profession, tool and spell. It never proves a live node.
pub fn known_resource_spell(snapshot: &Snapshot, node: &GatherNode) -> Option<u32> {
    let state = &snapshot.state;
    if !state.professions.known {
        return None;
    }
    let (skill, spells) = match node.kind {
        GatheringKind::Mining => {
            if !has_observed_tool_category(snapshot, MINING_TOOL_CATEGORY) {
                return None;
            }
            (MINING_SKILL, MINING_SPELLS)
        }
        GatheringKind::Herbalism => (HERBALISM_SKILL, HERBALISM_SPELLS),
        GatheringKind::Fishing => return None,
    };
    let skill = u32::from(state.professions.skill(skill));
    if skill == 0 || skill < node.required_skill {
        return None;
    }
    spells
        .iter()
        .copied()
        .find(|spell| state.capabilities.spells.contains(spell))
}

/// Ready state and map come only from the live object, never its display name.
pub fn ready_node_distance(snapshot: &Snapshot, object: &EntityState) -> Option<f32> {
    let from = snapshot.state.position.player?;
    let to = object.position?;
    if object.id.0 == 0 || object.kind != EntityKind::GameObject || !object.resource_node_ready {
        return None;
    }
    Some(Yards::between_world(from, to)?.0)
}

pub fn observed_resource_spell(snapshot: &Snapshot, target: EntityId) -> Option<u32> {
    let object = snapshot.state.entities.0.get(&target)?;
    ready_node_distance(snapshot, object)?;
    known_resource_spell(snapshot, stock_node(object.entry)?)
}

pub fn ready_to_gather(snapshot: &Snapshot, target: EntityId, spell: u32) -> bool {
    safe_to_gather(snapshot) && observed_resource_spell(snapshot, target) == Some(spell)
}

/// Candidate selection only: the lane must admit an exact supported travel cleanup.
pub fn gather_candidate(snapshot: &Snapshot, target: EntityId, spell: u32, cleanup: bool) -> bool {
    gather_candidate_safe(snapshot, cleanup)
        && observed_resource_spell(snapshot, target) == Some(spell)
}

pub(super) fn gather_candidate_safe(snapshot: &Snapshot, cleanup: bool) -> bool {
    if cleanup {
        stationary_gather_safety(snapshot)
    } else {
        safe_to_gather(snapshot)
    }
}

pub(super) fn has_observed_tool(snapshot: &Snapshot, tool: u32) -> bool {
    has_observed_tool_where(snapshot, |item| item == tool)
}

pub(super) fn has_observed_tool_category(snapshot: &Snapshot, category: u32) -> bool {
    has_observed_tool_where(snapshot, |item| {
        tool_category_skill(item, category).is_some_and(|(skill, rank)| {
            rank == 0 || snapshot.state.professions.skill(skill) >= rank
        })
    })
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
    stationary_gather_safety(snapshot)
        && snapshot
            .state
            .session
            .character_guid
            .map(EntityId)
            .and_then(|id| snapshot.state.entities.0.get(&id))
            .is_some_and(|entity| {
                entity.mounted() == Some(false) && entity.shapeshift_form == Some(0)
            })
}

fn stationary_gather_safety(snapshot: &Snapshot) -> bool {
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
        && !state
            .auras
            .has_any(player, &[wow_state::life::GHOST_AURA_SPELL_ID])
        && state
            .active_cast_at(player, wow_domain::time::Millis::wall_clock_now().0)
            .is_none()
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

    #[test]
    fn stock_combination_tools_match_only_their_supported_professions() {
        let mut state = AuthoritativeState::default();
        state.inventory.equipment_slots_authoritative = true;
        for (item, mining, skinning) in [
            (MINING_PICK, true, false),
            (SKINNING_KNIFE, false, true),
            (40772, true, true),  // Gnomish Army Knife
            (40892, true, false), // Hammer Pick
            (40893, true, true),  // Bladed Pickaxe
            (6948, false, false), // Hearthstone
        ] {
            state.inventory.equipped_items.insert(15, item);
            let snapshot = Snapshot::from_state(&state);
            assert_eq!(
                has_observed_tool_category(&snapshot, MINING_TOOL_CATEGORY),
                mining
            );
            assert_eq!(
                has_observed_tool_category(&snapshot, SKINNING_TOOL_CATEGORY),
                skinning
            );
        }
    }
}
