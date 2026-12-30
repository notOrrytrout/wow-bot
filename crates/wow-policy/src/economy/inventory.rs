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

/// Conservative space for receiving these items in the base backpack.
/// Equipped bags, equipment slots and newly consumed quest items are not
/// counted as vacant backpack space. A known level/restriction rejection by
/// the server remains authoritative; this is only a storage check.
pub(crate) fn backpack_slots_for_delivery(
    inventory: &InventoryState,
    quantities: impl IntoIterator<Item = (u32, u32)>,
) -> Option<u32> {
    let mut totals = BTreeMap::<u32, u32>::new();
    for (item, count) in quantities {
        if item == 0 || count == 0 {
            return None;
        }
        let total = totals.entry(item).or_default();
        *total = total.checked_add(count)?;
    }

    // Vacancies and item rows are published separately. Credit partial stacks
    // only if the two observations agree and every occupied slot is resolved.
    let observed = observed_backpack_items(inventory).collect::<Vec<_>>();
    let can_merge = inventory.free_slots_authoritative
        && inventory.instances_authoritative
        && inventory.current_loot.is_none()
        && observed.len() == inventory.instances.len()
        && observed.len() + usize::from(inventory.free_slots)
            == super::bank::BACKPACK_SLOT_RANGE.count()
        && observed
            .iter()
            .map(|instance| instance.backpack_slot)
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            == observed.len();

    totals.into_iter().try_fold(0u32, |slots, (item, count)| {
        let template = inventory
            .item_metadata
            .get(&item)
            .and_then(|metadata| metadata.auction_template);
        if let Some(limit) = template
            .map(|template| template.max_count)
            .filter(|limit| *limit > 0 && *limit < i32::MAX)
        {
            let limit = limit as u32;
            // A carried lower bound can prove a unique-count violation, but
            // cannot prove eligibility against bank/equipment or category caps.
            let backpack_count = if can_merge {
                observed
                    .iter()
                    .filter(|instance| instance.item == item)
                    .fold(0u32, |total, instance| total.saturating_add(instance.count))
            } else {
                0
            };
            let owned = inventory
                .carried_count(item)
                .unwrap_or(0)
                .max(backpack_count);
            if count > limit.saturating_sub(owned) {
                return None;
            }
        }
        // Legacy or nonpositive template counts do not provide finite stack
        // proof. Keep the old conservative one-slot-per-unit estimate.
        let stack = template
            .and_then(|template| u32::try_from(template.stackable).ok())
            .filter(|stack| *stack != 0)
            .unwrap_or(1)
            .min(i32::MAX as u32 - 1);
        // ITEM_FLAG_HAS_LOOT containers can refuse merges even when partially
        // filled. No credit from currently looted or unverified instances.
        const ITEM_FLAG_HAS_LOOT: u32 = 4;
        let remaining = if can_merge
            && stack > 1
            && template.is_some_and(|it| it.flags & ITEM_FLAG_HAS_LOOT == 0)
        {
            observed
                .iter()
                .filter(|instance| instance.item == item)
                .fold(count, |left, instance| {
                    left.saturating_sub(stack.saturating_sub(instance.count))
                })
        } else {
            count
        };
        slots.checked_add(remaining.div_ceil(stack))
    })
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
    fn delivery_uses_same_item_stacks_only_with_coherent_occupancy() {
        use wow_state::inventory::{AuctionTemplateEvidence, ItemTemplateMetadata};
        let item = 11;
        let mut inventory = InventoryState {
            free_slots: 1,
            free_slots_authoritative: true,
            instances_authoritative: true,
            ..Default::default()
        };
        for slot in 23u8..=37 {
            let guid = EntityId(u64::from(slot));
            inventory.instances.insert(
                guid,
                InventoryItemInstance {
                    item: if slot == 23 { item } else { 12 },
                    count: if slot == 23 { 18 } else { 1 },
                    guid,
                    backpack_slot: slot,
                },
            );
        }
        inventory.item_metadata.insert(
            item,
            ItemTemplateMetadata {
                auction_template: Some(AuctionTemplateEvidence {
                    flags: 0,
                    flags2: 0,
                    bonding: 0,
                    max_count: 0,
                    stackable: 20,
                }),
                ..Default::default()
            },
        );
        let slots =
            |inv: &InventoryState, quantity| backpack_slots_for_delivery(inv, [(item, quantity)]);
        assert_eq!(slots(&inventory, 2), Some(0));
        assert_eq!(slots(&inventory, 22), Some(1));
        assert_eq!(slots(&inventory, 23), Some(2));
        assert_eq!(
            backpack_slots_for_delivery(&inventory, [(item, 2), (item, 1)]),
            Some(1)
        );
        inventory.free_slots = 0; // A stale vacancy snapshot no longer matches.
        assert_eq!(slots(&inventory, 2), Some(1));
        inventory.free_slots = 1;
        inventory.instances_authoritative = false;
        assert_eq!(slots(&inventory, 22), Some(2));
        inventory.instances_authoritative = true;
        let template = inventory
            .item_metadata
            .get_mut(&item)
            .unwrap()
            .auction_template
            .as_mut()
            .unwrap();
        template.flags = 4; // An openable container cannot prove a merge.
        assert_eq!(slots(&inventory, 2), Some(1));
        inventory.item_metadata.remove(&item);
        assert_eq!(slots(&inventory, 2), Some(2));
    }

    #[test]
    fn delivery_rejects_known_unique_excess_and_overflow() {
        use wow_state::inventory::{AuctionTemplateEvidence, ItemTemplateMetadata};
        let mut inventory = InventoryState {
            totals_authoritative: true,
            ..Default::default()
        };
        inventory.items.insert(11, 9);
        inventory.item_metadata.insert(
            11,
            ItemTemplateMetadata {
                auction_template: Some(AuctionTemplateEvidence {
                    flags: 0,
                    flags2: 0,
                    bonding: 0,
                    max_count: 10,
                    stackable: 20,
                }),
                ..Default::default()
            },
        );
        assert_eq!(backpack_slots_for_delivery(&inventory, [(11, 1)]), Some(1));
        assert_eq!(
            backpack_slots_for_delivery(&inventory, [(11, 1), (11, 1)]),
            None
        );
        assert_eq!(
            backpack_slots_for_delivery(&inventory, [(12, u32::MAX), (12, 1)]),
            None
        );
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
