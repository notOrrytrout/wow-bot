use wow_state::Snapshot;

const REWARD_METADATA_WAIT: std::time::Duration = std::time::Duration::from_secs(8);

pub fn metadata_wait() -> std::time::Duration {
    REWARD_METADATA_WAIT
}

/// Return reward and equipped-item templates that are needed for a complete
/// comparison. Unknown reward templates are queried first; their equipment
/// slots identify any equipped templates needed on the next pass.
pub fn missing_score_metadata(snapshot: &Snapshot, reward_items: &[u32]) -> Vec<u32> {
    let inventory = &snapshot.state.inventory;
    let mut missing = Vec::new();
    for item in reward_items.iter().copied().filter(|item| *item != 0) {
        let Some(metadata) = inventory.item_metadata.get(&item) else {
            missing.push(item);
            continue;
        };
        for slot in crate::gear::equipment_comparison_slots(&snapshot.state, metadata) {
            if let Some(equipped) = inventory
                .equipped_items
                .get(&slot)
                .filter(|item| **item != 0)
                && !inventory.item_metadata.contains_key(equipped)
            {
                missing.push(*equipped);
            }
        }
    }
    missing.sort_unstable();
    missing.dedup();
    missing
}

/// Select the strongest authoritative equipment upgrade. When no reward can
/// be proven to improve an equipped slot, select the best known fallback by
/// vendor value and item level. The result is the server's zero-based choice
/// index, not an item id.
pub fn best_reward_index(snapshot: &Snapshot, reward_items: &[u32]) -> u32 {
    if reward_items.len() <= 1 {
        return 0;
    }
    let inventory = &snapshot.state.inventory;
    let mut best_upgrade: Option<(usize, f32)> = None;
    let mut best_fallback: Option<(usize, u64)> = None;

    for (index, item_id) in reward_items.iter().copied().enumerate() {
        let Some(metadata) = inventory.item_metadata.get(&item_id) else {
            continue;
        };
        let fallback = u64::from(metadata.sell_price) + u64::from(metadata.item_level) * 10;
        if best_fallback.is_none_or(|(_, score)| fallback > score) {
            best_fallback = Some((index, fallback));
        }
        let Some(delta) = crate::gear::equipment_reward_gain(snapshot, item_id) else {
            continue;
        };
        if best_upgrade.is_none_or(|(_, score)| delta > score) {
            best_upgrade = Some((index, delta));
        }
    }

    best_upgrade
        .map(|(index, _)| index)
        .or_else(|| best_fallback.map(|(index, _)| index))
        .map_or(0, |index| index as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::{EntityId, WorldPosition};
    use wow_state::{
        AuthoritativeState,
        entities::{EntityKind, EntityState},
        inventory::ItemTemplateMetadata,
    };

    fn metadata(item_level: u32, stat_value: i32) -> ItemTemplateMetadata {
        ItemTemplateMetadata {
            item_class: 4,
            subclass: 1,
            quality: 2,
            sell_price: item_level,
            inventory_type: 1,
            allowable_class: u32::MAX,
            item_level,
            required_level: 1,
            stats: vec![(4, stat_value)],
            armor: item_level,
            ..Default::default()
        }
    }

    fn snapshot() -> Snapshot {
        let mut state = AuthoritativeState::default();
        state.session.character_guid = Some(1);
        state.capabilities.class_id = Some(1);
        state.capabilities.specialization_tree = Some(0);
        state.inventory.equipment_authoritative = true;
        state.inventory.equipment_slots_authoritative = true;
        state.entities.0.insert(
            EntityId(1),
            EntityState {
                id: EntityId(1),
                kind: EntityKind::Player,
                level: Some(60),
                position: Some(WorldPosition::default()),
                ..Default::default()
            },
        );
        state.inventory.equipped_items.insert(0, 100);
        state.inventory.item_metadata.insert(100, metadata(10, 1));
        Snapshot::from_state(&state)
    }

    #[test]
    fn selects_the_strongest_usable_upgrade() {
        let mut snapshot = snapshot();
        snapshot
            .state
            .inventory
            .item_metadata
            .insert(200, metadata(20, 15));
        snapshot
            .state
            .inventory
            .item_metadata
            .insert(201, metadata(18, 10));
        assert_eq!(best_reward_index(&snapshot, &[201, 200]), 1);
    }

    #[test]
    fn fallback_uses_item_value_when_no_reward_is_an_upgrade() {
        let mut snapshot = snapshot();
        snapshot
            .state
            .inventory
            .item_metadata
            .insert(200, metadata(8, 1));
        snapshot
            .state
            .inventory
            .item_metadata
            .insert(201, metadata(9, 1));
        assert_eq!(best_reward_index(&snapshot, &[200, 201]), 1);
    }

    #[test]
    fn weapon_rewards_request_the_complementary_slot_metadata() {
        let mut snapshot = snapshot();
        let inventory = &mut snapshot.state.inventory;
        inventory.equipped_items.insert(15, 123);
        inventory.equipped_items.insert(16, 124);
        inventory.item_metadata.insert(
            200,
            ItemTemplateMetadata {
                item_class: 2,
                inventory_type: 17,
                subclass: 1,
                ..metadata(60, 20)
            },
        );
        inventory.item_metadata.insert(
            201,
            ItemTemplateMetadata {
                item_class: 4,
                inventory_type: 14,
                subclass: 6,
                ..metadata(60, 20)
            },
        );
        assert_eq!(missing_score_metadata(&snapshot, &[200]), vec![123, 124]);
        assert_eq!(missing_score_metadata(&snapshot, &[201]), vec![123, 124]);
        snapshot.state.inventory.equipped_items.insert(16, 0);
        snapshot.state.inventory.item_metadata.insert(
            123,
            ItemTemplateMetadata {
                item_class: 2,
                inventory_type: 17,
                subclass: 1,
                ..metadata(50, 15)
            },
        );
        assert!(missing_score_metadata(&snapshot, &[200, 201]).is_empty());
        assert!(crate::gear::equipment_score_comparison(&snapshot, 200).is_none());
        snapshot.state.professions.skills.insert(172, (1, 15));
        assert!(crate::gear::equipment_score_comparison(&snapshot, 200).is_some());
        assert!(crate::gear::equipment_score_comparison(&snapshot, 201).is_none());
    }

    #[test]
    fn one_hand_polearm_reward_also_requests_displaced_offhand_metadata() {
        let mut snapshot = snapshot();
        let inventory = &mut snapshot.state.inventory;
        inventory.equipped_items.insert(16, 124);
        inventory.item_metadata.insert(
            200,
            ItemTemplateMetadata {
                item_class: 2,
                inventory_type: 13,
                subclass: 6,
                ..metadata(60, 20)
            },
        );
        assert_eq!(missing_score_metadata(&snapshot, &[200]), vec![124]);
    }

    #[test]
    fn reward_for_a_confirmed_empty_slot_can_beat_the_vendor_fallback_at_zero_score() {
        let mut snap = snapshot();
        let ring = 310;
        let vendor = 311;
        snap.state.inventory.item_metadata.insert(
            ring,
            ItemTemplateMetadata {
                item_class: 4,
                inventory_type: 11,
                ..Default::default()
            },
        );
        snap.state.inventory.item_metadata.insert(
            vendor,
            ItemTemplateMetadata {
                sell_price: 1000,
                ..Default::default()
            },
        );
        assert_eq!(best_reward_index(&snap, &[vendor, ring]), 1);
        snap.state
            .inventory
            .equipped_items
            .extend([(10, ring), (11, ring)]);
        assert_eq!(best_reward_index(&snap, &[vendor, ring]), 0);
    }

    #[test]
    fn fallback_distinguishes_one_copper_at_large_item_values() {
        let mut snapshot = snapshot();
        for (id, sell_price) in [(1, u32::MAX - 1), (2, u32::MAX)] {
            snapshot.state.inventory.item_metadata.insert(
                id,
                ItemTemplateMetadata {
                    sell_price,
                    ..Default::default()
                },
            );
        }
        assert_eq!(best_reward_index(&snapshot, &[1, 2]), 1);
    }

    #[test]
    fn missing_reward_and_equipped_templates_are_reported() {
        let mut snapshot = snapshot();
        snapshot.state.inventory.item_metadata.remove(&100);
        assert_eq!(missing_score_metadata(&snapshot, &[200]), vec![200]);
        snapshot
            .state
            .inventory
            .item_metadata
            .insert(200, metadata(20, 15));
        assert_eq!(missing_score_metadata(&snapshot, &[200]), vec![100]);
    }
}
