use std::collections::BTreeMap;
use wow_state::Snapshot;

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
