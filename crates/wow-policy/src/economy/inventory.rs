use std::collections::BTreeMap;
use wow_domain::EntityId;
use wow_state::{
    Snapshot,
    inventory::{InventoryItemInstance, InventoryState},
};

/// Shared evidence for automatic use from the base backpack. Inventory
/// totals, equipped items, and stale or conflicting GUIDs aren't instances
/// the caller can use.
fn observed_backpack_row(
    inventory: &InventoryState,
    key: EntityId,
    instance: &InventoryItemInstance,
) -> bool {
    inventory.instances_authoritative
        && key.0 != 0
        && key == instance.guid
        && instance.count > 0
        && super::bank::BACKPACK_SLOT_RANGE.contains(&instance.backpack_slot)
}

pub(crate) fn observed_backpack_items(
    inventory: &InventoryState,
) -> impl Iterator<Item = &InventoryItemInstance> {
    inventory.instances.iter().filter_map(|(&key, instance)| {
        observed_backpack_row(inventory, key, instance).then_some(instance)
    })
}

pub(crate) fn observed_backpack_item(
    inventory: &InventoryState,
    guid: EntityId,
) -> Option<&InventoryItemInstance> {
    inventory
        .instances
        .get(&guid)
        .filter(|instance| observed_backpack_row(inventory, guid, instance))
}

/// Check total quantities across repeated rows; never wrap an oversized request.
pub(crate) fn has_item_quantities(
    state: &Snapshot,
    quantities: impl IntoIterator<Item = (u32, u32)>,
) -> bool {
    let mut totals = BTreeMap::<u32, u32>::new();
    quantities.into_iter().all(|(item, count)| {
        let total = totals.entry(item).or_default();
        let Some(next) = total.checked_add(count) else {
            return false;
        };
        *total = next;
        state.state.inventory.has(item, next)
    })
}
pub fn has_item(state: &Snapshot, item: u32, count: u32) -> bool {
    state.state.inventory.has(item, count)
}
pub fn has_space(state: &Snapshot) -> bool {
    state.state.inventory.free_slots > 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_state::AuthoritativeState;

    #[test]
    fn backpack_lookup_and_iteration_share_exact_instance_evidence() {
        let row = |guid, slot, count| InventoryItemInstance {
            item: 11,
            guid: EntityId(guid),
            backpack_slot: slot,
            count,
        };
        let mut inventory = InventoryState::default();
        inventory.instances.extend([
            (EntityId(0), row(0, 23, 1)),
            (EntityId(1), row(2, 23, 1)),
            (EntityId(3), row(3, 22, 1)),
            (EntityId(4), row(4, 39, 1)),
            (EntityId(5), row(5, 23, 0)),
            (EntityId(6), row(6, 23, 1)),
            (EntityId(7), row(7, 38, 1)),
        ]);
        assert!(observed_backpack_items(&inventory).next().is_none());
        assert!(observed_backpack_item(&inventory, EntityId(6)).is_none());
        inventory.instances_authoritative = true;
        assert_eq!(
            observed_backpack_items(&inventory)
                .map(|item| item.guid)
                .collect::<Vec<_>>(),
            [EntityId(6), EntityId(7)]
        );
        for i in 0..8 {
            assert_eq!(
                observed_backpack_item(&inventory, EntityId(i)).is_some(),
                matches!(i, 6 | 7),
                "GUID {i}",
            );
        }
    }

    #[test]
    fn quantity_check_does_not_saturate_a_request_larger_than_the_inventory_counter() {
        let mut state = AuthoritativeState::default();
        state.inventory.items.insert(8, u32::MAX);
        let snapshot = Snapshot::from_state(&state);
        assert!(has_item_quantities(&snapshot, [(8, u32::MAX - 1), (8, 1)]));
        assert!(!has_item_quantities(&snapshot, [(8, u32::MAX), (8, 1)]));
    }
}

/// Fail closed for destructive item movement while an active quest's needs
/// are unknown. Both inventory objectives and creature/GO drop objectives count.
pub fn protected_active_quest_items(
    quests: &wow_state::quests::QuestState,
) -> Option<std::collections::BTreeSet<u32>> {
    let mut items = std::collections::BTreeSet::new();
    for id in quests.active.keys() {
        let quest = quests.definitions.get(id)?;
        items.extend(quest.items.iter().map(|objective| objective.item));
        items.extend(
            quest
                .targets
                .iter()
                .map(|objective| objective.item_drop)
                .filter(|id| *id != 0),
        );
    }
    Some(items)
}

#[cfg(test)]
mod quest_protection_tests {
    use super::*;
    use wow_state::{
        AuthoritativeState,
        quests::{QuestDefinition, QuestTargetKind, QuestTargetObjective},
    };

    #[test]
    fn active_quest_protection_waits_for_definition_and_includes_drop_objectives() {
        let mut state = AuthoritativeState::default();
        state.quests.active.insert(456, Default::default());
        assert!(protected_active_quest_items(&state.quests).is_none());
        state.quests.definitions.insert(
            456,
            QuestDefinition {
                quest: 456,
                title: String::new(),
                poi_map: None,
                poi_x: None,
                poi_y: None,
                targets: vec![QuestTargetObjective {
                    slot: 0,
                    kind: QuestTargetKind::Creature,
                    entry: 1,
                    required: 1,
                    item_drop: 789,
                    text: String::new(),
                }],
                items: Vec::new(),
            },
        );
        assert_eq!(
            protected_active_quest_items(&state.quests)
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
            vec![789]
        );
    }
}
