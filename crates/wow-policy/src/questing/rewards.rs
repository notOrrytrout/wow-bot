use wow_state::{Snapshot, inventory::InventoryState, quests::QuestTurnInStage};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RewardBackpackSpace {
    pub slots: u32,
    /// True only when every item in a complete, spell-free offer can merge
    /// into an existing verified stack. Itemless offers have a separate proof.
    pub merge_only: bool,
}

/// Calculate the selected choice and all known fixed items together so they
/// cannot each independently reserve the same free slot or partial stack.
pub fn reward_backpack_space(
    inventory: &InventoryState,
    stage: &QuestTurnInStage,
    index: u32,
) -> Option<RewardBackpackSpace> {
    if !stage.valid_reward_index(index) {
        return None;
    }
    let QuestTurnInStage::OfferReward {
        reward_items,
        reward_counts,
        fixed_rewards,
        ..
    } = stage
    else {
        return None;
    };
    let chosen = reward_items
        .get(index as usize)
        .copied()
        .zip(reward_counts.get(index as usize).copied());
    let fixed = fixed_rewards
        .as_ref()
        .map_or(&[][..], |fixed| fixed.items.as_slice());
    if fixed.len() > 4 {
        return None;
    }
    let slots = crate::economy::inventory::backpack_slots_for_delivery(
        inventory,
        chosen.into_iter().chain(fixed.iter().copied()),
    )?;
    Some(RewardBackpackSpace {
        slots,
        merge_only: slots == 0
            && (chosen.is_some() || !fixed.is_empty())
            && fixed_rewards
                .as_ref()
                .is_some_and(|fixed| !fixed.has_reward_spell),
    })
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

/// Marginal usable bag capacity gained after allocating existing owned bags
/// to verified vacant bag slots. Do not project space from unknown holdings.
fn reward_bag_gain(
    snapshot: &Snapshot,
    metadata: &wow_state::inventory::ItemTemplateMetadata,
) -> u32 {
    let state = &snapshot.state;
    let inventory = &state.inventory;
    if !inventory.free_slots_authoritative
        || !inventory.instances_authoritative
        || !inventory.equipment_slots_authoritative
    {
        return 0;
    }
    let Some(class) = state.capabilities.class_id else {
        return 0;
    };
    let Some(level) = state
        .session
        .character_guid
        .map(wow_domain::EntityId)
        .and_then(|id| crate::gear::player_level(snapshot, id))
    else {
        return 0;
    };
    let level = level.min(255) as u8;
    if !crate::gear::container_can_equip(metadata, class, level) {
        return 0;
    }
    let vacant = (19u8..=22)
        .filter(|slot| {
            inventory
                .equipped_items
                .get(slot)
                .is_none_or(|item| *item == 0)
        })
        .count();
    if vacant == 0 {
        return 0;
    }
    let mut bags = Vec::new();
    for instance in inventory
        .instances
        .values()
        .filter(|instance| crate::gear::backpack_equip_candidate(inventory, instance))
    {
        let Some(md) = inventory.item_metadata.get(&instance.item) else {
            return 0;
        };
        if crate::gear::container_can_equip(md, class, level) {
            bags.push(md.container_slots);
        }
    }
    bags.sort_unstable_by(|a, b| b.cmp(a));
    metadata
        .container_slots
        .saturating_sub(bags.get(vacant - 1).copied().unwrap_or(0))
}

/// Select by strongest established usable equipment gain, then by the
/// verified capacity gain, then by the offered quantity times conservative
/// vendor liquidation value. A protected reward's nominal price is not cash.
/// Equal proceeds/gain retain the original offer order. Unknown metadata or
/// quantity cannot prove which of multiple choices is best.
pub fn best_reward_index(
    snapshot: &Snapshot,
    reward_items: &[u32],
    reward_counts: &[u32],
) -> Option<u32> {
    if reward_items.len() != reward_counts.len()
        || reward_items.len() > 6
        || reward_items.contains(&0)
        || reward_counts.contains(&0)
    {
        return None;
    }
    // There is no economic decision for a forced choice or zero-choice offer.
    if reward_items.len() <= 1 {
        return Some(0);
    }
    let inventory = &snapshot.state.inventory;
    let mut best_upgrade: Option<(usize, f32, u64)> = None;
    let mut best_bag: Option<(usize, u32)> = None;
    let mut best_fallback: Option<(usize, u64)> = None;
    for (index, (&item_id, &count)) in reward_items.iter().zip(reward_counts).enumerate() {
        let metadata = inventory.item_metadata.get(&item_id)?;
        let proceeds = crate::economy::vendor::reward_vendor_proceeds(snapshot, item_id, count);
        let bag_gain = reward_bag_gain(snapshot, metadata);
        if bag_gain > 0 && best_bag.is_none_or(|(_, capacity)| bag_gain > capacity) {
            best_bag = Some((index, bag_gain));
        }
        if best_fallback.is_none_or(|(_, value)| proceeds > value) {
            best_fallback = Some((index, proceeds));
        }
        let Some(delta) = crate::gear::equipment_reward_gain(snapshot, item_id)? else {
            continue;
        };
        if best_upgrade
            .is_none_or(|(_, gain, value)| delta > gain || (delta == gain && proceeds > value))
        {
            best_upgrade = Some((index, delta, proceeds));
        }
    }
    best_upgrade
        .map(|(i, _, _)| i as u32)
        .or_else(|| best_bag.map(|(i, _)| i as u32))
        .or_else(|| best_fallback.map(|(i, _)| i as u32))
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

    fn choose(snapshot: &Snapshot, items: &[u32]) -> Option<u32> {
        best_reward_index(snapshot, items, &vec![1; items.len()])
    }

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
        assert_eq!(choose(&snapshot, &[201, 200]), Some(1));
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
        assert_eq!(choose(&snapshot, &[200, 201]), Some(1));
    }

    #[test]
    fn protection_reward_selects_value_without_displacing_the_shield() {
        let mut snapshot = snapshot();
        snapshot.state.capabilities.specialization_tree = Some(2);
        snapshot.state.capabilities.spells.insert(674);
        snapshot.state.professions.known = true;
        snapshot.state.professions.skills.insert(43, (300, 300));
        snapshot.state.professions.skills.insert(55, (300, 300));
        let inv = &mut snapshot.state.inventory;
        let sword = |inventory_type, subclass, value| ItemTemplateMetadata {
            item_class: 2,
            subclass,
            inventory_type,
            item_level: 60,
            quality: 2,
            required_level: 1,
            damage_min: 100.,
            damage_max: 150.,
            delay_ms: 2000,
            sell_price: value,
            ..Default::default()
        };
        inv.equipped_items.insert(15, 1000);
        inv.equipped_items.insert(16, 1001);
        inv.item_metadata.insert(1000, sword(13, 7, 10));
        inv.item_metadata.insert(
            1001,
            ItemTemplateMetadata {
                item_class: 4,
                subclass: 6,
                inventory_type: 14,
                armor: 50,
                ..Default::default()
            },
        );
        inv.item_metadata.insert(200, sword(17, 8, 200));
        inv.item_metadata.insert(201, sword(22, 7, 300));
        inv.item_metadata.insert(
            203,
            ItemTemplateMetadata {
                item_class: 15,
                quality: 0,
                sell_price: 5,
                ..Default::default()
            },
        );
        assert!(missing_score_metadata(&snapshot, &[200, 201]).is_empty());
        assert_eq!(
            choose(&snapshot, &[200, 201]),
            Some(0),
            "protected rewards retain offer order without claiming cash"
        );
        assert_eq!(
            choose(&snapshot, &[200, 201, 203]),
            Some(2),
            "realizable sale value wins over protected weapons"
        );
        for item in [200, 201] {
            assert_eq!(
                crate::gear::equipment_reward_gain(&snapshot, item),
                Some(None)
            );
            assert!(
                crate::gear::equipment_score_comparison(&snapshot, item).is_none(),
                "actual gear selection preserves shield"
            );
        }
        // A real usable gain always takes priority over vendor value.
        snapshot
            .state
            .inventory
            .item_metadata
            .insert(202, metadata(80, 40));
        assert_eq!(choose(&snapshot, &[200, 201, 202]), Some(2));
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
                item_class: 15,
                sell_price: 1000,
                ..Default::default()
            },
        );
        assert_eq!(choose(&snap, &[vendor, ring]), Some(1));
        snap.state
            .inventory
            .equipped_items
            .extend([(10, ring), (11, ring)]);
        assert_eq!(choose(&snap, &[vendor, ring]), Some(0));
    }

    #[test]
    fn protected_reward_has_no_liquidation_value_and_vacant_bag_capacity_beats_junk() {
        let mut s = snapshot();
        let i = &mut s.state.inventory;
        i.instances_authoritative = true;
        i.free_slots_authoritative = true;
        i.free_slots = 0;
        i.item_metadata.insert(
            200,
            ItemTemplateMetadata {
                item_class: 7,
                quality: 2,
                sell_price: 2000,
                ..Default::default()
            },
        );
        i.item_metadata.insert(
            201,
            ItemTemplateMetadata {
                item_class: 15,
                quality: 0,
                sell_price: 1,
                ..Default::default()
            },
        );
        i.item_metadata.insert(
            202,
            ItemTemplateMetadata {
                item_class: 1,
                inventory_type: 18,
                container_slots: 6,
                sell_price: 0,
                ..Default::default()
            },
        );
        assert_eq!(
            choose(&s, &[200, 201]),
            Some(1),
            "protected materials are not realized copper"
        );
        assert_eq!(
            choose(&s, &[201, 202]),
            Some(1),
            "usable bag adds six real future slots"
        );
        s.state
            .inventory
            .equipped_items
            .extend((19u8..=22).map(|slot| (slot, 202)));
        assert_eq!(
            choose(&s, &[201, 202]),
            Some(0),
            "no invented bag replacement capacity"
        );
    }

    #[test]
    fn fallback_distinguishes_one_copper_at_large_item_values() {
        let mut snapshot = snapshot();
        for (id, sell_price) in [(1, u32::MAX - 1), (2, u32::MAX)] {
            snapshot.state.inventory.item_metadata.insert(
                id,
                ItemTemplateMetadata {
                    item_class: 15,
                    sell_price,
                    ..Default::default()
                },
            );
        }
        assert_eq!(choose(&snapshot, &[1, 2]), Some(1));
    }

    #[test]
    fn verified_upgrade_beats_expensive_non_upgrade_and_equal_gain_keeps_order() {
        let mut s = snapshot();
        let mut upgrade = metadata(20, 15);
        upgrade.sell_price = 1;
        let mut equal = upgrade.clone();
        equal.sell_price = 2;
        let mut worse = metadata(8, 1);
        worse.sell_price = 10000;
        s.state
            .inventory
            .item_metadata
            .extend([(200, upgrade), (201, equal), (202, worse)]);
        assert_eq!(choose(&s, &[202, 200]), Some(1));
        assert_eq!(choose(&s, &[200, 201]), Some(0));
        assert_eq!(best_reward_index(&s, &[200, 201], &[3, 1]), Some(0));
    }

    #[test]
    fn no_upgrade_uses_total_vendor_value_without_item_level_bonus() {
        let mut s = snapshot();
        let mut low = metadata(1, 0);
        low.sell_price = 9;
        let mut high = metadata(9, 0);
        high.sell_price = 8;
        s.state
            .inventory
            .item_metadata
            .extend([(200, low), (201, high)]);
        assert_eq!(choose(&s, &[201, 200]), Some(1));
        assert_eq!(best_reward_index(&s, &[200, 201], &[1, 2]), Some(1));
    }

    #[test]
    fn item_level_and_quality_alone_do_not_count_as_actual_reward_upgrade() {
        let mut s = snapshot();
        let current = s.state.inventory.item_metadata[&100].clone();
        let mut higher = current.clone();
        higher.item_level = 100;
        higher.quality = 5;
        higher.sell_price = 1;
        let mut same = current;
        same.sell_price = 100;
        s.state
            .inventory
            .item_metadata
            .extend([(200, higher), (201, same)]);
        assert_eq!(choose(&s, &[200, 201]), Some(1));
    }

    #[test]
    fn grape_manifest_real_equal_vendor_prices_and_equivalent_slots_keep_offer_order() {
        let mut s = snapshot();
        s.state.entities.0.get_mut(&EntityId(1)).unwrap().level = Some(6);
        let mut cloak = metadata(5, 0);
        cloak.inventory_type = 16;
        cloak.sell_price = 7;
        let mut belt = metadata(5, 0);
        belt.inventory_type = 6;
        belt.sell_price = 7;
        s.state.inventory.item_metadata.extend([
            (11475, cloak.clone()),
            (2690, belt.clone()),
            (302, cloak),
            (303, belt),
        ]);
        s.state
            .inventory
            .equipped_items
            .extend([(14, 302), (5, 303)]);
        assert_eq!(choose(&s, &[11475, 2690]), Some(0));
        assert_eq!(choose(&s, &[2690, 11475]), Some(0));
    }

    #[test]
    fn unknown_choices_and_equipment_defer_but_verified_zero_is_not_unknown() {
        let mut s = snapshot();
        s.state.inventory.item_metadata.insert(
            200,
            ItemTemplateMetadata {
                sell_price: 0,
                ..Default::default()
            },
        );
        assert_eq!(choose(&s, &[200, 201]), None);
        s.state.inventory.item_metadata.insert(
            201,
            ItemTemplateMetadata {
                sell_price: 0,
                ..Default::default()
            },
        );
        assert_eq!(choose(&s, &[200, 201]), Some(0));
        assert_eq!(best_reward_index(&s, &[200, 201], &[]), None);
        assert_eq!(best_reward_index(&s, &[200, 201], &[1, 0]), None);
        assert_eq!(best_reward_index(&s, &[0], &[1]), None);
        assert_eq!(best_reward_index(&s, &[], &[]), Some(0));
        assert_eq!(best_reward_index(&s, &[999], &[1]), Some(0));
        s.state
            .inventory
            .item_metadata
            .insert(201, metadata(20, 15));
        s.state.inventory.equipment_slots_authoritative = false;
        assert_eq!(choose(&s, &[200, 201]), None);
        s.state.inventory.equipment_slots_authoritative = true;
        s.state.inventory.item_metadata.remove(&100);
        assert_eq!(choose(&s, &[200, 201]), None);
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
