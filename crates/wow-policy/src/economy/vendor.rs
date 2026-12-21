use wow_domain::EntityId;
use wow_state::Snapshot;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VendorTrashCandidate {
    pub item: u32,
    pub guid: EntityId,
    pub count: u32,
    pub unit_sell_price: u32,
}

/// Return only known gray items that are safe to sell. Unknown items and
/// protected item classes remain in the bags.
pub fn safe_gray_item_sales(state: &Snapshot) -> Vec<VendorTrashCandidate> {
    safe_item_sales(state, None)
}

/// Broader cleanup is only authorized by an observed full inventory.
pub fn safe_bag_relief_sales(state: &Snapshot) -> Vec<VendorTrashCandidate> {
    let inventory = &state.state.inventory;
    let class = (inventory.free_slots_authoritative && inventory.free_slots == 0)
        .then_some(state.state.capabilities.class_id)
        .flatten();
    safe_item_sales(state, class)
}

fn safe_item_sales(state: &Snapshot, unusable_gear_class: Option<u8>) -> Vec<VendorTrashCandidate> {
    if !state.state.inventory.instances_authoritative {
        return Vec::new();
    }
    let Some(quest_items) = super::inventory::protected_active_quest_items(&state.state.quests)
    else {
        return Vec::new();
    };
    let mut candidates: Vec<_> = state
        .state
        .inventory
        .instances
        .values()
        .filter_map(|instance| {
            let metadata = state.state.inventory.item_metadata.get(&instance.item)?;
            let protected_class = matches!(metadata.item_class, 0 | 1 | 5 | 7 | 12 | 13);
            let unusable_gear = matches!(metadata.quality, 1 | 2)
                && unusable_gear_class.is_some_and(|class| {
                    crate::gear::permanently_unusable_equipment(metadata, class)
                })
                && state
                    .state
                    .inventory
                    .owned_item_permanent_enchants
                    .get(&instance.guid)
                    == Some(&0);
            if instance.count == 0
                || !super::bank::BACKPACK_SLOT_RANGE.contains(&instance.backpack_slot)
                || protected_class
                || (metadata.quality != 0 && !unusable_gear)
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
