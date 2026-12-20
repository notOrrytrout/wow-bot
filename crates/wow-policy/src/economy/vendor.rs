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
    if !state.state.inventory.instances_authoritative {
        return Vec::new();
    }
    let quest_items: std::collections::BTreeSet<u32> = state
        .state
        .quests
        .active
        .keys()
        .filter_map(|quest| state.state.quests.definitions.get(quest))
        .flat_map(|quest| quest.items.iter().map(|objective| objective.item))
        .collect();
    state
        .state
        .inventory
        .instances
        .values()
        .filter_map(|instance| {
            let metadata = state.state.inventory.item_metadata.get(&instance.item)?;
            let protected_class = matches!(metadata.item_class, 0 | 1 | 5 | 7 | 12 | 13);
            if instance.count == 0
                || !super::bank::BACKPACK_SLOT_RANGE.contains(&instance.backpack_slot)
                || protected_class
                || metadata.quality != 0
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
        .collect()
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
}
