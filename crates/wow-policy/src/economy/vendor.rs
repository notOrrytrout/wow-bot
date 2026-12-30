use std::collections::BTreeSet;
use wow_domain::EntityId;
use wow_state::{
    Snapshot,
    inventory::{ItemTemplateMetadata, VendorOffer},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VendorTrashCandidate {
    pub item: u32,
    pub guid: EntityId,
    pub count: u32,
    pub unit_sell_price: u32,
}

impl VendorTrashCandidate {
    pub fn allows_sale(&self, item: u32, guid: EntityId, count: u32) -> bool {
        self.item == item && self.guid == guid && count > 0 && count <= self.count
    }
}

/// Return only known gray items that are safe to sell. Unknown items and
/// protected item classes remain in the bags.
pub fn safe_gray_item_sales(state: &Snapshot) -> Vec<VendorTrashCandidate> {
    safe_item_sales(state, None, false, false)
}

/// Broader cleanup is authorized by an observed full inventory, or at
/// level `< 10` to sell clearly inferior worn-slot gear for money.
pub fn safe_bag_relief_sales(state: &Snapshot) -> Vec<VendorTrashCandidate> {
    let inventory = &state.state.inventory;
    let is_sub_10 = state
        .state
        .session
        .character_guid
        .map(EntityId)
        .and_then(|player| crate::gear::player_level(state, player))
        .is_some_and(|lvl| lvl < 10);
    let class = ((inventory.free_slots_authoritative && inventory.free_slots == 0) || is_sub_10)
        .then_some(state.state.capabilities.class_id)
        .flatten();
    let full = inventory.free_slots_authoritative && inventory.free_slots == 0;
    safe_item_sales(state, class, is_sub_10 || full, true)
        .into_iter()
        .filter(|sale| {
            !full
                || inventory
                    .instances
                    .get(&sale.guid)
                    .is_some_and(|row| row.count == sale.count)
        })
        .collect()
}

/// Routine cleanup can sell proven unusable or inferior ordinary gear at any
/// level, even when bags have space. Keep upgrades and unknown equipment.
pub fn safe_nearby_vendor_sales(state: &Snapshot) -> Vec<VendorTrashCandidate> {
    safe_item_sales(state, state.state.capabilities.class_id, true, true)
        .into_iter()
        .filter(|candidate| {
            crate::gear::usable_equipment_upgrade(state, candidate.item) == Some(false)
        })
        .collect()
}

/// The shared protection check includes active quest needs, observed spell
/// reagents and all reviewed learned-recipe inputs/tools. Unknown quest needs
/// prevent destructive item movement. Trade goods remain protected until
/// auction or known bank-disposal evidence is available.
fn protected_items(state: &Snapshot) -> Option<BTreeSet<u32>> {
    let mut items = super::inventory::protected_active_quest_items(&state.state.quests)?;
    items.insert(6948);
    items.extend(
        crate::combat::spells::reagent_item_counts(state.state.capabilities.spells.iter().copied())
            .into_keys(),
    );
    for recipe in state
        .state
        .professions
        .known_recipes
        .iter()
        .filter_map(|id| crate::gathering::crafting::craft_recipe(*id))
    {
        items.extend(recipe.reagents.iter().map(|(id, _)| *id));
        items.extend(recipe.tool_items.iter().copied());
    }
    // The auction view is not ownership evidence. Preserve possible auction
    // candidates until a real net-value quote and exact item route exist.
    items.extend(
        state
            .state
            .inventory
            .auction
            .listings
            .values()
            .map(|listing| listing.item),
    );
    items.extend(state.state.inventory.trade.our_items.keys().copied());
    Some(items)
}

fn protected_template(metadata: &ItemTemplateMetadata) -> bool {
    matches!(metadata.item_class, 1 | 5 | 7 | 12 | 13) || crate::gear::is_fishing_pole(metadata)
}

fn ordinary_sale_template(
    state: &Snapshot,
    metadata: &ItemTemplateMetadata,
    class: Option<u8>,
    sell_inferior_gear: bool,
) -> bool {
    if protected_template(metadata) || metadata.item_class == 0 || metadata.sell_price == 0 {
        return false;
    }
    if metadata.quality == 0 {
        return true;
    }
    // Rare/epic items require binding, collectible and auction evidence not
    // currently available from the item query. Never infer those facts.
    if !matches!(metadata.quality, 1 | 2) {
        return false;
    }
    if class.is_some_and(|class| crate::gear::permanently_unusable_equipment(metadata, class)) {
        return true;
    }
    sell_inferior_gear
        && matches!(metadata.item_class, 2 | 4)
        && state
            .state
            .session
            .character_guid
            .map(EntityId)
            .is_some_and(|player| {
                crate::gear::best_slot(
                    state,
                    player,
                    metadata,
                    Some(crate::gear::UpgradePolicy::Owned),
                )
                .is_some_and(|comparison| !comparison.qualifies(crate::gear::UpgradePolicy::Owned))
            })
}

/// Potential liquidation value of a reward *template*. The actual received
/// GUID still needs authoritative ownership and enchant evidence before sale.
/// No copper is promised for protected gear, supplies, materials or an unknown
/// or positive equipment comparison.
pub(crate) fn reward_vendor_proceeds(state: &Snapshot, item: u32, count: u32) -> u64 {
    let Some(protected) = protected_items(state) else {
        return 0;
    };
    let Some(metadata) = state.state.inventory.item_metadata.get(&item) else {
        return 0;
    };
    if protected.contains(&item)
        || !ordinary_sale_template(state, metadata, state.state.capabilities.class_id, true)
        || crate::gear::usable_equipment_upgrade(state, item) != Some(false)
    {
        return 0;
    }
    u64::from(metadata.sell_price) * u64::from(count)
}

fn safe_item_sales(
    state: &Snapshot,
    unusable_gear_class: Option<u8>,
    sell_inferior_gear: bool,
    include_surplus: bool,
) -> Vec<VendorTrashCandidate> {
    let inventory = &state.state.inventory;
    if !inventory.instances_authoritative {
        return Vec::new();
    }
    let Some(protected) = protected_items(state) else {
        return Vec::new();
    };
    let mut candidates: Vec<_> = super::inventory::observed_backpack_items(inventory)
        .filter_map(|instance| {
            let metadata = inventory.item_metadata.get(&instance.item)?;
            if protected.contains(&instance.item)
                || (metadata.quality != 0
                    && inventory.owned_item_permanent_enchants.get(&instance.guid) != Some(&0))
                || inventory
                    .equipped_item_instances
                    .values()
                    .any(|worn| worn.guid == instance.guid)
                || !ordinary_sale_template(state, metadata, unusable_gear_class, sell_inferior_gear)
            {
                return None;
            }
            Some(VendorTrashCandidate {
                item: instance.item,
                guid: instance.guid,
                count: instance.count,
                unit_sell_price: metadata.sell_price,
            })
        })
        .collect();
    if include_surplus {
        candidates.extend(supply_surplus_sales(state, &protected));
    }
    // Under observed bag pressure, freeing a real slot has value. A partial
    // stack can yield copper but cannot create a slot. Prefer full eligible
    // stacks, then preserve the ordinary quality order. Supply tiers were
    // already reserved/allocated deterministically by the surplus selector.
    let full = inventory.free_slots_authoritative && inventory.free_slots == 0;
    candidates.sort_by_key(|candidate| {
        let metadata = &inventory.item_metadata[&candidate.item];
        let whole = inventory
            .instances
            .get(&candidate.guid)
            .is_some_and(|instance| instance.count == candidate.count);
        (
            full && !whole,
            metadata.quality,
            if metadata.item_class == 0 {
                metadata.required_level
            } else {
                0
            },
            if metadata.item_class == 0 {
                metadata.item_level
            } else {
                0
            },
            candidate.guid,
        )
    });
    candidates
}

/// Establish category reserves once across the whole set of observed usable
/// stacks. Allocate surplus only once, even for dual food/drink items. Do not
/// treat unsupported or level-gated supplies as disposable.
fn supply_surplus_sales(state: &Snapshot, protected: &BTreeSet<u32>) -> Vec<VendorTrashCandidate> {
    use crate::maintenance::{
        recovery_supply_kind_mask, recovery_supply_reserve_targets, recovery_supply_usable_mask,
    };
    let inventory = &state.state.inventory;
    if !inventory.free_slots_authoritative
        || !inventory.totals_authoritative
        || inventory.trade.open
    {
        return Vec::new();
    }
    let Some(targets) = recovery_supply_reserve_targets(state) else {
        return Vec::new();
    };
    let mut totals = [0u32; 5];
    let mut by_item = std::collections::BTreeMap::<u32, u32>::new();
    let mut supplies = Vec::new();
    // Complete item observations, not projected counts or item-name guesses.
    for instance in super::inventory::observed_backpack_items(inventory) {
        let Some(metadata) = inventory.item_metadata.get(&instance.item) else {
            return Vec::new();
        };
        let mask = recovery_supply_kind_mask(metadata);
        if !mask.iter().any(|kind| *kind)
            || protected.contains(&instance.item)
            || inventory
                .equipped_item_instances
                .values()
                .any(|worn| worn.guid == instance.guid)
        {
            continue;
        }
        let usable = recovery_supply_usable_mask(state, metadata);
        // Bandages have no verified automatic use path yet. Retain them.
        // A zero resource target is valid only when the basic item is usable
        // and the resource is positively not needed.
        if mask[2]
            || !crate::combat::consumables::consumable_usable(state, metadata)
            || (0..5).any(|i| mask[i] && targets[i] > 0 && !usable[i])
        {
            continue;
        }
        let entry = by_item.entry(instance.item).or_default();
        let Some(count) = entry.checked_add(instance.count) else {
            return Vec::new();
        };
        *entry = count;
        for i in 0..5 {
            if usable[i] {
                let Some(total) = totals[i].checked_add(instance.count) else {
                    return Vec::new();
                };
                totals[i] = total;
            }
        }
        if metadata.sell_price > 0 && metadata.quality <= 2 {
            supplies.push((instance, metadata, mask, usable));
        }
    }
    if by_item
        .into_iter()
        .any(|(id, count)| inventory.carried_count(id) != Some(count))
    {
        return Vec::new();
    }
    // Lower tier surplus first, so higher-level usable supplies remain.
    supplies.sort_by_key(|(instance, metadata, _, _)| {
        (metadata.required_level, metadata.item_level, instance.guid)
    });
    let mut result = Vec::new();
    while !supplies.is_empty() {
        let available = |(instance, _, mask, usable): &(
            &wow_state::inventory::InventoryItemInstance,
            &ItemTemplateMetadata,
            [bool; 5],
            [bool; 5],
        )| {
            (0..5)
                .filter(|&i| mask[i] && usable[i] && targets[i] > 0)
                .fold(instance.count, |count, i| {
                    count.min(totals[i].saturating_sub(targets[i]))
                })
        };
        // In full bags prefer an independently safe whole stack over a
        // partial one; recompute surplus after every allocation.
        let whole = (inventory.free_slots == 0)
            .then(|| {
                supplies
                    .iter()
                    .position(|row| available(row) == row.0.count)
            })
            .flatten();
        let index = whole.or_else(|| supplies.iter().position(|row| available(row) > 0));
        let Some(index) = index else { break };
        let count = available(&supplies[index]);
        let (instance, metadata, _, usable) = supplies.remove(index);
        for i in 0..5 {
            if usable[i] {
                totals[i] -= count;
            }
        }
        result.push(VendorTrashCandidate {
            item: instance.item,
            guid: instance.guid,
            count,
            unit_sell_price: metadata.sell_price,
        });
    }
    result
}

/// Check a single ordinary copper-priced lot against a caller's budget.
/// Item suitability, purchase authority, and extra spending caps remain
/// the caller’s responsibility.
pub(crate) fn standard_lot_affordable(offer: &VendorOffer, budget_copper: u64) -> bool {
    offer.extended_cost == 0
        && offer.buy_count > 0
        && offer.stock.is_none_or(|stock| stock >= offer.buy_count)
        && u64::from(offer.price_copper) <= budget_copper
}

pub(crate) fn copper_after_maintenance_reserve(money_copper: u64) -> u64 {
    money_copper.saturating_sub(wow_domain::MAINTENANCE_PURCHASE_MONEY_RESERVE_COPPER)
}

pub fn vendor_interaction_valid(state: &Snapshot, vendor: EntityId) -> bool {
    state.state.inventory.vendor == Some(vendor)
        && state
            .state
            .entities
            .0
            .get(&vendor)
            .is_some_and(|e| e.interactable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_state::{
        AuthoritativeState,
        inventory::{InventoryItemInstance, ItemTemplateMetadata},
    };

    fn supply_surplus_fixture() -> AuthoritativeState {
        use wow_state::entities::EntityState;
        let mut state = AuthoritativeState::default();
        state.session.character_guid = Some(7);
        state.capabilities.class_id = Some(8);
        state.entities.0.insert(
            EntityId(7),
            EntityState {
                level: Some(20),
                power_type: Some(0),
                power: Some((100, 100)),
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        state.inventory.instances_authoritative = true;
        state.inventory.totals_authoritative = true;
        state.inventory.free_slots_authoritative = true;
        state.inventory.free_slots = 0;
        for (id, count, name, subclass, level) in [
            (101, 6, "Stale Bread", 5, 1),
            (102, 9, "Fresh Bread", 5, 10),
            (103, 15, "Refreshing Water", 5, 1),
            (104, 3, "Conjured Refreshment", 5, 1),
            (105, 8, "Lesser Healing Potion", 1, 1),
            (106, 20, "Linen Bandage", 7, 1),
            (107, 10, "Fine Bread", 5, 80),
        ] {
            let guid = EntityId(u64::from(id));
            state.inventory.instances.insert(
                guid,
                InventoryItemInstance {
                    item: id,
                    guid,
                    backpack_slot: 23 + (id - 101) as u8,
                    count,
                },
            );
            state.inventory.items.insert(id, count);
            state.inventory.item_metadata.insert(
                id,
                ItemTemplateMetadata {
                    name: name.into(),
                    item_class: 0,
                    subclass,
                    quality: 1,
                    sell_price: 1,
                    use_spell_id: 1,
                    required_level: level,
                    ..Default::default()
                },
            );
        }
        state
    }

    #[test]
    fn surplus_sales_share_category_reserves_across_stacks_and_preserve_level_gated_supplies() {
        let mut state = supply_surplus_fixture();
        let snapshot = Snapshot::from_state(&state);
        let sales = safe_nearby_vendor_sales(&snapshot);
        let sold = |id| {
            sales
                .iter()
                .filter(|row| row.item == id)
                .map(|row| row.count)
                .sum::<u32>()
        };
        assert_eq!(
            sold(101) + sold(102) + sold(104),
            8,
            "retain ten currently usable food"
        );
        assert_eq!(
            sold(103) + sold(104),
            8,
            "retain ten currently usable water"
        );
        assert_eq!(sold(105), 3, "retain five healing potions");
        assert_eq!(sold(106), 0, "unsupported bandage remains protected");
        assert_eq!(sold(107), 0, "higher-level food is not obsolete");
        assert_eq!(
            sales.first().unwrap().item,
            101,
            "whole weak stack frees a slot"
        );
        // Unknown free slots, unknown template or incomplete counts do not permit surplus sale.
        state.inventory.free_slots_authoritative = false;
        assert!(safe_nearby_vendor_sales(&Snapshot::from_state(&state)).is_empty());
        state.inventory.free_slots_authoritative = true;
        state.inventory.items.insert(101, 5);
        assert!(safe_nearby_vendor_sales(&Snapshot::from_state(&state)).is_empty());
        state.inventory.items.insert(101, 6);
        state.inventory.item_metadata.remove(&102);
        assert!(safe_nearby_vendor_sales(&Snapshot::from_state(&state)).is_empty());
    }

    #[test]
    fn non_mana_class_can_sell_water_but_never_quest_bound_supply() {
        let mut state = supply_surplus_fixture();
        state.capabilities.class_id = Some(1);
        state.entities.0.get_mut(&EntityId(7)).unwrap().power_type = Some(1);
        let sales = safe_nearby_vendor_sales(&Snapshot::from_state(&state));
        assert!(
            sales
                .iter()
                .any(|sale| sale.item == 103 && sale.count == 15)
        );
        state.quests.active.insert(900, Default::default());
        assert!(
            safe_nearby_vendor_sales(&Snapshot::from_state(&state)).is_empty(),
            "unknown active quest needs protect inventory"
        );
    }

    #[test]
    fn standard_lot_checks_stock_currency_and_budget_independently() {
        let lot = VendorOffer {
            slot: 1,
            item: 2,
            price_copper: 40,
            buy_count: 5,
            stock: Some(5),
            extended_cost: 0,
        };
        assert!(standard_lot_affordable(&lot, 40));
        assert!(standard_lot_affordable(
            &VendorOffer {
                stock: None,
                ..lot.clone()
            },
            40
        ));
        assert!(!standard_lot_affordable(&lot, 39));
        for changed in [
            VendorOffer {
                stock: Some(4),
                ..lot.clone()
            },
            VendorOffer {
                buy_count: 0,
                ..lot.clone()
            },
            VendorOffer {
                extended_cost: 1,
                ..lot.clone()
            },
        ] {
            assert!(!standard_lot_affordable(&changed, u64::MAX));
        }
        let reserve = wow_domain::MAINTENANCE_PURCHASE_MONEY_RESERVE_COPPER;
        assert_eq!(copper_after_maintenance_reserve(reserve - 1), 0);
        assert_eq!(copper_after_maintenance_reserve(reserve + 40), 40);
    }

    #[test]
    fn nearby_cleanup_preserves_gray_upgrades_and_unknown_equipment() {
        use wow_state::entities::EntityState;
        let mut state = AuthoritativeState::default();
        let player = EntityId(7);
        state.session.character_guid = Some(player.0);
        state.capabilities.class_id = Some(8);
        state.entities.0.insert(
            player,
            EntityState {
                level: Some(10),
                ..Default::default()
            },
        );
        state.inventory.instances_authoritative = true;
        state.inventory.instances.insert(
            EntityId(5),
            InventoryItemInstance {
                item: 42,
                guid: EntityId(5),
                backpack_slot: 23,
                count: 1,
            },
        );
        state.inventory.item_metadata.insert(
            42,
            ItemTemplateMetadata {
                item_class: 4,
                subclass: 1,
                inventory_type: 1,
                armor: 10,
                sell_price: 10,
                ..Default::default()
            },
        );
        assert_eq!(
            safe_bag_relief_sales(&Snapshot::from_state(&state)).len(),
            1
        );
        assert!(safe_nearby_vendor_sales(&Snapshot::from_state(&state)).is_empty());
        state.inventory.equipment_slots_authoritative = true;
        assert!(safe_nearby_vendor_sales(&Snapshot::from_state(&state)).is_empty());
        state.inventory.item_metadata.insert(
            43,
            ItemTemplateMetadata {
                item_class: 4,
                subclass: 1,
                inventory_type: 1,
                armor: 100,
                ..Default::default()
            },
        );
        state.inventory.equipped_items.insert(0, 43);
        assert_eq!(
            safe_nearby_vendor_sales(&Snapshot::from_state(&state)).len(),
            1
        );
    }

    #[test]
    fn nearby_cleanup_sells_proven_inferior_ordinary_gear_at_higher_levels() {
        use wow_state::entities::EntityState;
        let mut state = AuthoritativeState::default();
        let player = EntityId(7);
        let guid = EntityId(5);
        state.session.character_guid = Some(player.0);
        state.capabilities.class_id = Some(8);
        state.entities.0.insert(
            player,
            EntityState {
                level: Some(20),
                ..Default::default()
            },
        );
        state.inventory.instances_authoritative = true;
        state.inventory.equipment_slots_authoritative = true;
        state.inventory.free_slots_authoritative = true;
        state.inventory.free_slots = 8;
        state.inventory.instances.insert(
            guid,
            InventoryItemInstance {
                item: 42,
                guid,
                backpack_slot: 23,
                count: 1,
            },
        );
        state.inventory.item_metadata.insert(
            42,
            ItemTemplateMetadata {
                name: "Old cloth hood".into(),
                item_class: 4,
                subclass: 1,
                inventory_type: 1,
                armor: 10,
                quality: 2,
                sell_price: 10,
                ..Default::default()
            },
        );
        state.inventory.item_metadata.insert(
            43,
            ItemTemplateMetadata {
                item_class: 4,
                subclass: 1,
                inventory_type: 1,
                armor: 100,
                quality: 2,
                ..Default::default()
            },
        );
        state.inventory.equipped_items.insert(0, 43);
        assert!(
            safe_nearby_vendor_sales(&Snapshot::from_state(&state)).is_empty(),
            "unknown enchant"
        );
        state
            .inventory
            .owned_item_permanent_enchants
            .insert(guid, 0);
        for quality in [1, 2] {
            state.inventory.item_metadata.get_mut(&42).unwrap().quality = quality;
            let snapshot = Snapshot::from_state(&state);
            assert!(
                safe_bag_relief_sales(&snapshot).is_empty(),
                "no bag pressure"
            );
            assert_eq!(safe_nearby_vendor_sales(&snapshot).len(), 1);
        }
        state.inventory.item_metadata.get_mut(&42).unwrap().quality = 3;
        assert!(
            safe_nearby_vendor_sales(&Snapshot::from_state(&state)).is_empty(),
            "rare gear protected"
        );
        state.inventory.item_metadata.get_mut(&42).unwrap().quality = 2;
        state
            .inventory
            .owned_item_permanent_enchants
            .insert(guid, 42);
        assert!(
            safe_nearby_vendor_sales(&Snapshot::from_state(&state)).is_empty(),
            "enchanted gear protected"
        );
        state
            .inventory
            .owned_item_permanent_enchants
            .insert(guid, 0);
        state.inventory.item_metadata.get_mut(&42).unwrap().armor = 200;
        assert!(
            safe_nearby_vendor_sales(&Snapshot::from_state(&state)).is_empty(),
            "upgrade protected"
        );
    }

    #[test]
    fn cleanup_requires_complete_comparison_before_selling_an_inferior_ring() {
        use wow_state::entities::EntityState;
        let mut state = AuthoritativeState::default();
        let player = EntityId(7);
        let guid = EntityId(5);
        state.session.character_guid = Some(player.0);
        state.capabilities.class_id = Some(8);
        state.entities.0.insert(
            player,
            EntityState {
                level: Some(9),
                ..Default::default()
            },
        );
        let inv = &mut state.inventory;
        inv.instances_authoritative = true;
        inv.equipment_slots_authoritative = true;
        inv.free_slots_authoritative = true;
        inv.free_slots = 5;
        inv.instances.insert(
            guid,
            InventoryItemInstance {
                item: 42,
                guid,
                backpack_slot: 23,
                count: 1,
            },
        );
        inv.owned_item_permanent_enchants.insert(guid, 0);
        let ring = |intellect| ItemTemplateMetadata {
            item_class: 4,
            inventory_type: 11,
            quality: 2,
            sell_price: 10,
            stats: vec![(5, intellect)],
            ..Default::default()
        };
        inv.item_metadata.insert(42, ring(10));
        inv.item_metadata.insert(43, ring(100));
        inv.equipped_items.insert(10, 43);
        inv.equipped_items.insert(11, 44);
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(crate::gear::usable_equipment_upgrade(&snapshot, 42), None);
        assert!(safe_nearby_vendor_sales(&snapshot).is_empty());
        assert!(safe_bag_relief_sales(&snapshot).is_empty());
        // Only the missing equipped template changes.
        state.inventory.item_metadata.insert(44, ring(1));
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(
            crate::gear::usable_equipment_upgrade(&snapshot, 42),
            Some(true)
        );
        assert!(safe_nearby_vendor_sales(&snapshot).is_empty());
        assert!(safe_bag_relief_sales(&snapshot).is_empty());
        state.inventory.item_metadata.insert(44, ring(100));
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(
            crate::gear::usable_equipment_upgrade(&snapshot, 42),
            Some(false)
        );
        assert_eq!(safe_nearby_vendor_sales(&snapshot).len(), 1);
        assert_eq!(safe_bag_relief_sales(&snapshot).len(), 1);
    }

    #[test]
    fn cleanup_preserves_fishing_tools_even_without_learned_fishing() {
        use wow_state::entities::EntityState;
        let mut state = AuthoritativeState::default();
        let player = EntityId(7);
        state.session.character_guid = Some(player.0);
        state.capabilities.class_id = Some(1);
        state.entities.0.insert(
            player,
            EntityState {
                level: Some(9),
                ..Default::default()
            },
        );
        state.professions.known = true;
        let inv = &mut state.inventory;
        inv.instances_authoritative = true;
        inv.equipment_slots_authoritative = true;
        inv.free_slots_authoritative = true;
        inv.free_slots = 0;
        for (id, quality, subclass, inventory_type) in [
            (1, 0, 20, 17),
            (2, 1, 20, 17),
            (3, 2, 20, 17),
            (4, 1, 19, 26),
            (5, 0, 0, 0),
        ] {
            let g = EntityId(id.into());
            inv.instances.insert(
                g,
                InventoryItemInstance {
                    item: id,
                    guid: g,
                    backpack_slot: 23 + id as u8,
                    count: 1,
                },
            );
            inv.owned_item_permanent_enchants.insert(g, 0);
            inv.item_metadata.insert(
                id,
                ItemTemplateMetadata {
                    item_class: if id == 5 { 15 } else { 2 },
                    subclass,
                    inventory_type,
                    quality,
                    sell_price: 10,
                    ..Default::default()
                },
            );
        }
        let snapshot = Snapshot::from_state(&state);
        for sale in [
            safe_gray_item_sales(&snapshot),
            safe_bag_relief_sales(&snapshot),
            safe_nearby_vendor_sales(&snapshot),
        ] {
            assert!(
                sale.iter().all(|item| item.item > 3),
                "retain fishing tools, not combat alternatives"
            );
            assert!(
                sale.iter().any(|item| item.item == 5),
                "ordinary gray junk remains eligible"
            );
        }
        assert!(
            safe_bag_relief_sales(&snapshot)
                .iter()
                .any(|item| item.item == 4),
            "permanently unusable wand remains eligible"
        );
        assert!(!crate::gear::permanently_unusable_equipment(
            &state.inventory.item_metadata[&2],
            1
        ));
        assert_eq!(
            crate::gear::usable_equipment_upgrade(&snapshot, 2),
            Some(false)
        );
    }

    #[test]
    fn gray_sales_do_not_use_stale_inventory_or_non_backpack_items() {
        let mut state = AuthoritativeState::default();
        state.inventory.instances.insert(
            EntityId(5),
            InventoryItemInstance {
                item: 42,
                guid: EntityId(5),
                backpack_slot: 23,
                count: 1,
            },
        );
        state.inventory.item_metadata.insert(
            42,
            ItemTemplateMetadata {
                item_class: 2,
                sell_price: 10,
                ..Default::default()
            },
        );
        assert!(safe_gray_item_sales(&Snapshot::from_state(&state)).is_empty());
        state.inventory.instances_authoritative = true;
        assert_eq!(safe_gray_item_sales(&Snapshot::from_state(&state)).len(), 1);
        state
            .inventory
            .instances
            .get_mut(&EntityId(5))
            .unwrap()
            .backpack_slot = 15;
        assert!(safe_gray_item_sales(&Snapshot::from_state(&state)).is_empty());
    }
    #[test]
    fn full_bag_sales_keep_trainable_enchanted_rare_and_unknown_items() {
        let mut state = AuthoritativeState::default();
        state.capabilities.class_id = Some(1);
        state.inventory.instances_authoritative = true;
        state.inventory.free_slots_authoritative = true;
        // Gray pants first, then a wand (a warrior can never learn it).
        // Keep a gun (trainable), an enchanted wand, a rare wand, and an
        // ordinary wand whose enchant state isn't known.
        for (id, class, subclass, kind, quality, enchant) in [
            (1, 4, 1, 7, 0, Some(0)),
            (2, 2, 19, 26, 1, Some(0)),
            (3, 2, 3, 26, 1, Some(0)),
            (4, 2, 19, 26, 1, Some(55)),
            (5, 2, 19, 26, 3, Some(0)),
            (6, 2, 19, 26, 1, None),
        ] {
            let guid = EntityId(id.into());
            state.inventory.instances.insert(
                guid,
                InventoryItemInstance {
                    item: id,
                    guid,
                    backpack_slot: 23 + id as u8,
                    count: 1,
                },
            );
            state.inventory.item_metadata.insert(
                id,
                ItemTemplateMetadata {
                    item_class: class,
                    subclass,
                    inventory_type: kind,
                    quality,
                    sell_price: 10,
                    required_level: 60,
                    ..Default::default()
                },
            );
            if let Some(enchant) = enchant {
                state
                    .inventory
                    .owned_item_permanent_enchants
                    .insert(guid, enchant);
            }
        }
        let ids = |state: &AuthoritativeState| {
            safe_bag_relief_sales(&Snapshot::from_state(state))
                .iter()
                .map(|sale| sale.item)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&state), vec![1, 2]);
        state.inventory.free_slots = 1;
        assert_eq!(ids(&state), vec![1]);
        state.inventory.free_slots = 0;
        state.quests.active.insert(77, Default::default());
        assert!(
            ids(&state).is_empty(),
            "unknown quest needs must block a sale"
        );
    }
}
