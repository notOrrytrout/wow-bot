use wow_domain::EntityId;
use wow_state::{
    Snapshot,
    entities::{EntityKind, FactionReaction},
    inventory::InventoryItemInstance,
};

use super::consumables::CombatItemUse;

// Stock AzerothCore item_template item ID, use spell and required level.
// Build 12340 Spell.dbc: these are instant self-target energize spells,
// category 100. Stock item_template gives each a 120-second category
// cooldown (stricter than the base spell category's 60 seconds).
const GEMS: [(u32, u32, u32); 6] = [
    (5514, 5405, 28),
    (5513, 10052, 38),
    (8007, 10057, 48),
    (8008, 10058, 58),
    (22044, 27103, 68),
    (33312, 42987, 77),
];

const CRITICAL_MANA_PERCENT: u64 = 20;
const THREAT_RADIUS_YARDS: f32 = 18.0;

pub fn is_stock_mana_gem(item: u32) -> bool {
    GEMS.iter().any(|gem| gem.0 == item)
}

fn ready_mage(snapshot: &Snapshot, player: EntityId, now_ms: u64) -> Option<u32> {
    let state = &snapshot.state;
    if !state.session.in_world
        || state.session.character_guid != Some(player.0)
        || state.session.world_entry_revision.is_none()
        || state.capabilities.class_id != Some(8)
        || !state.inventory.instances_authoritative
        || state.desync.suspect
        || !crate::safety::player_can_do_stationary_work(snapshot)
        || state.active_cast_at(player, now_ms).is_some()
        || GEMS.iter().any(|(_, spell, _)| {
            state
                .capabilities
                .spell_cooldowns
                .get(spell)
                .is_some_and(|deadline| *deadline > now_ms)
        })
    {
        return None;
    }
    let caster = state.entities.0.get(&player)?;
    let (health, max_health) = caster.health?;
    let (mana, max_mana) = caster.power?;
    if caster.kind != EntityKind::Player
        || caster.in_combat() != Some(false)
        || caster.mounted() != Some(false)
        || health == 0
        || health > max_health
        || caster.power_type != Some(0)
        || max_mana == 0
        || u64::from(mana) * 100 > u64::from(max_mana) * CRITICAL_MANA_PERCENT
    {
        return None;
    }
    if state.auras.by_entity.get(&player)?.values().any(|aura| {
        aura.spell == wow_state::life::GHOST_AURA_SPELL_ID || aura.positive == Some(false)
    }) {
        return None;
    }
    let position = state.position.player.filter(|p| p.point.is_finite())?;
    if super::engagement::survival_attacker(snapshot).is_some()
        || state.entities.0.values().any(|enemy| {
            matches!(enemy.kind, EntityKind::Unit | EntityKind::Player)
                && !enemy.is_dead()
                && (enemy.hostile || enemy.faction_reaction == FactionReaction::Hostile)
                && enemy.position.is_none_or(|other| {
                    other.map == position.map
                        && (!other.point.is_finite()
                            || other.point.distance(position.point) <= THREAT_RADIUS_YARDS)
                })
        })
    {
        return None;
    }
    caster.level
}

fn use_spell(snapshot: &Snapshot, instance: &InventoryItemInstance, level: u32) -> Option<u32> {
    let &(_, spell, required_level) = GEMS.iter().find(|gem| gem.0 == instance.item)?;
    let metadata = snapshot.state.inventory.item_metadata.get(&instance.item)?;
    (instance.guid.0 != 0
        && instance.count > 0
        && crate::economy::bank::BACKPACK_SLOT_RANGE.contains(&instance.backpack_slot)
        && metadata.use_spell_id == spell
        && metadata.required_level == required_level
        && level >= required_level
        && (metadata.allowable_class == 0 || metadata.allowable_class & (1 << 7) != 0))
        .then_some(spell)
}

pub fn select(snapshot: &Snapshot, player: EntityId, now_ms: u64) -> Option<CombatItemUse> {
    let level = ready_mage(snapshot, player, now_ms)?;
    snapshot
        .state
        .inventory
        .instances
        .iter()
        .filter_map(|(guid, instance)| {
            if *guid != instance.guid {
                return None;
            }
            Some(CombatItemUse {
                item: instance.item,
                instance: instance.clone(),
                spell: use_spell(snapshot, instance, level)?,
            })
        })
        .min_by_key(|selection| {
            let rank = GEMS
                .iter()
                .position(|gem| gem.0 == selection.item)
                .unwrap_or_default();
            (
                std::cmp::Reverse(rank),
                selection.instance.backpack_slot,
                selection.instance.guid,
            )
        })
}

pub fn validates(
    snapshot: &Snapshot,
    player: EntityId,
    item: u32,
    item_guid: EntityId,
    backpack_slot: u8,
    spell: u32,
    now_ms: u64,
) -> bool {
    let Some(level) = ready_mage(snapshot, player, now_ms) else {
        return false;
    };
    snapshot
        .state
        .inventory
        .instances
        .get(&item_guid)
        .is_some_and(|instance| {
            instance.guid == item_guid
                && instance.item == item
                && instance.backpack_slot == backpack_slot
                && use_spell(snapshot, instance, level) == Some(spell)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::{StateRevision, WorldPosition};
    use wow_state::{AuthoritativeState, entities::EntityState, inventory::ItemTemplateMetadata};

    fn mage_with_mana_gems() -> AuthoritativeState {
        let mut state = AuthoritativeState::default();
        let player = EntityId(1);
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.revision = StateRevision(1);
        state.session.world_entry_revision = Some(state.revision);
        state.capabilities.class_id = Some(8);
        state.position.player = Some(WorldPosition::default());
        state.auras.by_entity.insert(player, Default::default());
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                level: Some(80),
                health: Some((100, 100)),
                power: Some((20, 100)),
                power_type: Some(0),
                unit_flags: Some(0),
                mount_display_id: Some(0),
                ..Default::default()
            },
        );
        state.inventory.instances_authoritative = true;
        for (guid, slot, item, spell, required_level) in [
            (EntityId(2), 23, 5514, 5405, 28),
            (EntityId(3), 25, 33312, 42987, 77),
        ] {
            state.inventory.instances.insert(
                guid,
                InventoryItemInstance {
                    item,
                    guid,
                    backpack_slot: slot,
                    count: 1,
                },
            );
            state.inventory.item_metadata.insert(
                item,
                ItemTemplateMetadata {
                    use_spell_id: spell,
                    required_level,
                    ..Default::default()
                },
            );
        }
        state
    }

    fn selected(state: &AuthoritativeState) -> Option<u32> {
        select(&Snapshot::from_state(state), EntityId(1), 50).map(|gem| gem.item)
    }

    #[test]
    fn mana_gem_uses_strongest_current_instance_only_with_stock_metadata() {
        let mut state = mage_with_mana_gems();
        assert_eq!(selected(&state), Some(33312));
        state
            .inventory
            .item_metadata
            .get_mut(&33312)
            .unwrap()
            .use_spell_id = 123;
        assert_eq!(selected(&state), Some(5514));
        state.entities.0.get_mut(&EntityId(1)).unwrap().level = Some(27);
        assert_eq!(selected(&state), None);
        state.entities.0.get_mut(&EntityId(1)).unwrap().level = Some(28);
        state.capabilities.spell_cooldowns.insert(42987, 51);
        assert_eq!(
            selected(&state),
            None,
            "any observed gem cooldown blocks the shared category"
        );
        state.capabilities.spell_cooldowns.clear();
        state.inventory.instances_authoritative = false;
        assert_eq!(selected(&state), None);
    }

    #[test]
    fn mana_gem_does_not_interrupt_motion_active_casts_or_nearby_threats() {
        let mut state = mage_with_mana_gems();
        state.position.moving = true;
        assert_eq!(selected(&state), None);
        state.position.moving = false;
        state.active_casts.insert(
            EntityId(1),
            wow_state::ActiveCastState {
                spell: 116,
                started_at_ms: 1,
                ends_at_ms: 100,
            },
        );
        assert_eq!(selected(&state), None);
        state.active_casts.clear();
        state.entities.0.insert(
            EntityId(8),
            EntityState {
                id: EntityId(8),
                kind: EntityKind::Unit,
                hostile: true,
                position: Some(WorldPosition::default()),
                ..Default::default()
            },
        );
        assert_eq!(selected(&state), None);
        state.entities.0.remove(&EntityId(8));
        state.entities.0.get_mut(&EntityId(1)).unwrap().power = Some((21, 100));
        assert_eq!(selected(&state), None);
    }
}
