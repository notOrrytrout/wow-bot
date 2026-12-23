use wow_domain::EntityId;
use wow_state::{Snapshot, inventory::VendorOffer};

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
    safe_item_sales(state, None, false)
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
    safe_item_sales(state, class, is_sub_10)
}

/// Routine cleanup can sell proven unusable or inferior ordinary gear at any
/// level, even when bags have space. Keep upgrades and unknown equipment.
pub fn safe_nearby_vendor_sales(state: &Snapshot) -> Vec<VendorTrashCandidate> {
    safe_item_sales(state, state.state.capabilities.class_id, true)
        .into_iter()
        .filter(|candidate| {
            crate::gear::usable_equipment_upgrade(state, candidate.item) == Some(false)
        })
        .collect()
}

fn safe_item_sales(
    state: &Snapshot,
    unusable_gear_class: Option<u8>,
    sell_inferior_gear: bool,
) -> Vec<VendorTrashCandidate> {
    if !state.state.inventory.instances_authoritative {
        return Vec::new();
    }
    let Some(quest_items) = super::inventory::protected_active_quest_items(&state.state.quests)
    else {
        return Vec::new();
    };
    let player = state.state.session.character_guid.map(EntityId);
    let mut candidates: Vec<_> = state
        .state
        .inventory
        .instances
        .values()
        .filter_map(|instance| {
            let metadata = state.state.inventory.item_metadata.get(&instance.item)?;
            let protected_class = matches!(metadata.item_class, 0 | 1 | 5 | 7 | 12 | 13);
            let unenchanted = state
                .state
                .inventory
                .owned_item_permanent_enchants
                .get(&instance.guid)
                == Some(&0);
            let unusable_gear = matches!(metadata.quality, 1 | 2)
                && unusable_gear_class.is_some_and(|class| {
                    crate::gear::permanently_unusable_equipment(metadata, class)
                })
                && unenchanted;
            let inferior_gear = sell_inferior_gear
                && state.state.inventory.equipment_slots_authoritative
                && matches!(metadata.item_class, 2 | 4)
                && matches!(metadata.quality, 1 | 2)
                && unenchanted
                && player.is_some_and(|p| {
                    crate::gear::best_slot(
                        state,
                        p,
                        metadata,
                        Some(crate::gear::UpgradePolicy::Owned),
                    )
                    .is_some_and(|c| !c.qualifies(crate::gear::UpgradePolicy::Owned))
                });
            if instance.count == 0
                || !super::bank::BACKPACK_SLOT_RANGE.contains(&instance.backpack_slot)
                || protected_class
                || (metadata.quality != 0 && !unusable_gear && !inferior_gear)
                || metadata.sell_price == 0
                || quest_items.contains(&instance.item)
                || instance.item == 6948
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
    candidates.sort_by_key(|candidate| {
        (
            state.state.inventory.item_metadata[&candidate.item].quality,
            candidate.guid,
        )
    });
    candidates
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
