//! Optional Warlock stones must not spend the shards kept for recovery.
use super::{MaintenanceDecision, preferred_warlock_demon_spells};
use crate::combat::{readiness::check_spell_readiness, spells};
use std::{collections::BTreeMap, time::Instant};
use wow_domain::{EntityId, time::Millis};
use wow_state::{Snapshot, inventory::InventoryItemInstance};

pub const SOUL_SHARD: u32 = 6_265;
const EMERGENCY_SHARD_MINIMUM: u32 = 1;
const CREATE_HEALTHSTONE_FAMILY: u32 = 5699;
const CREATE_SOULSTONE_FAMILY: u32 = 693;

/// Cost for a modeled stock Healthstone or Soulstone spell. Other spells are
/// not subject to the optional-stone budget.
pub fn warlock_stone_shard_cost(spell: u32) -> Option<u32> {
    matches!(
        spells::metadata(spell)?.family_id,
        CREATE_HEALTHSTONE_FAMILY | CREATE_SOULSTONE_FAMILY
    )
    .then(|| {
        spells::reagent_item_counts([spell])
            .get(&SOUL_SHARD)
            .copied()
            .unwrap_or(0)
    })
}

/// Some(false) means an optional stone would dip below the observed budget,
/// or the quantity is not authoritative. Readiness still applies separately.
pub fn warlock_stone_creation_allowed(snapshot: &Snapshot, spell: u32) -> Option<bool> {
    let cost = warlock_stone_shard_cost(spell)?;
    if cost == 0 {
        return Some(true);
    }
    let state = &snapshot.state;
    let known_recovery_spells = preferred_warlock_demon_spells(snapshot)
        .iter()
        .copied()
        .filter(|summon| state.capabilities.spells.contains(summon));
    let reserve = spells::reagent_item_counts(known_recovery_spells)
        .get(&SOUL_SHARD)
        .copied()
        .unwrap_or_default()
        .max(EMERGENCY_SHARD_MINIMUM);
    Some(
        state
            .inventory
            .carried_count(SOUL_SHARD)
            .and_then(|count| count.checked_sub(cost))
            .is_some_and(|after| after >= reserve),
    )
}

/// Create missing stones, then prepare an available Soulstone on self.
pub(super) fn decide(
    snapshot: &Snapshot,
    player: EntityId,
    retry_after: &BTreeMap<(u32, EntityId), Instant>,
    now: Instant,
    can_spend_shards: bool,
) -> Option<MaintenanceDecision> {
    let inventory = &snapshot.state.inventory;
    let backpack_known = inventory.instances_authoritative
        && crate::economy::inventory::observed_backpack_items(inventory)
            .all(|row| inventory.item_metadata.contains_key(&row.item));
    let has_healthstone = inventory_has_named_use_spell(snapshot, "healthstone");
    if backpack_known
        && !has_healthstone
        && let Some(spell) = highest_ready_creation(
            snapshot,
            player,
            CREATE_HEALTHSTONE_FAMILY,
            retry_after,
            now,
            can_spend_shards,
        )
    {
        return Some(MaintenanceDecision::Cast {
            family: "warlock_create_healthstone".into(),
            spell,
            target: player,
        });
    }

    let soulstone = soulstone_instance(snapshot);
    if backpack_known
        && soulstone.is_none()
        && let Some(spell) = highest_ready_creation(
            snapshot,
            player,
            CREATE_SOULSTONE_FAMILY,
            retry_after,
            now,
            can_spend_shards,
        )
    {
        return Some(MaintenanceDecision::Cast {
            family: "warlock_create_soulstone".into(),
            spell,
            target: player,
        });
    }

    let item = soulstone?;
    let spell = snapshot
        .state
        .inventory
        .item_metadata
        .get(&item.item)?
        .use_spell_id;
    if spell == 0 {
        return None;
    }
    if retry_after
        .get(&(spell, player))
        .is_some_and(|deadline| *deadline > now)
    {
        return None;
    }
    if snapshot
        .state
        .auras
        .by_entity
        .get(&player)?
        .values()
        .any(|aura| {
            aura.spell == spell
                || spells::metadata(aura.spell).is_some_and(|metadata| {
                    metadata
                        .name
                        .to_ascii_lowercase()
                        .contains("soulstone resurrection")
                })
        })
    {
        return None;
    }
    Some(MaintenanceDecision::UseItemInstance {
        item: item.item,
        item_guid: item.guid,
        backpack_slot: item.backpack_slot,
        spell,
        target: player,
    })
}

fn highest_ready_creation(
    snapshot: &Snapshot,
    player: EntityId,
    family: u32,
    retry_after: &BTreeMap<(u32, EntityId), Instant>,
    now: Instant,
    can_spend_shards: bool,
) -> Option<u32> {
    snapshot
        .state
        .capabilities
        .spells
        .iter()
        .copied()
        .filter(|spell| {
            spells::metadata(*spell).is_some_and(|metadata| metadata.family_id == family)
        })
        .filter(|spell| {
            (can_spend_shards || warlock_stone_shard_cost(*spell) == Some(0))
                && warlock_stone_creation_allowed(snapshot, *spell) == Some(true)
        })
        .filter(|spell| {
            !retry_after
                .get(&(*spell, player))
                .is_some_and(|deadline| *deadline > now)
        })
        .filter(|spell| {
            check_spell_readiness(snapshot, *spell, Some(player), Millis::wall_clock_now().0)
                .is_ok()
        })
        .max()
}

fn inventory_has_named_use_spell(snapshot: &Snapshot, name: &str) -> bool {
    named_use_items(snapshot, name).next().is_some()
}

fn soulstone_instance(snapshot: &Snapshot) -> Option<&InventoryItemInstance> {
    named_use_items(snapshot, "soulstone")
        .min_by_key(|instance| (instance.backpack_slot, instance.guid))
}

fn named_use_items<'a>(
    snapshot: &'a Snapshot,
    name: &'a str,
) -> impl Iterator<Item = &'a InventoryItemInstance> {
    let inventory = &snapshot.state.inventory;
    crate::economy::inventory::observed_backpack_items(inventory).filter(move |instance| {
        let Some(metadata) = inventory.item_metadata.get(&instance.item) else {
            return false;
        };
        metadata.use_spell_id != 0
            && (metadata.name.to_ascii_lowercase().contains(name)
                || spells::metadata(metadata.use_spell_id)
                    .is_some_and(|spell| spell.name.to_ascii_lowercase().contains(name)))
    })
}
