//! Conservative encounter-pressure modifiers. These are policy estimates,
//! never authority to engage a target or issue a gameplay command.
use wow_infra::world_knowledge::{CreatureRank, creature_rank};
use wow_state::{capabilities::CapabilityState, inventory::EquipmentCondition};

/// Largest observed level advantage permitted by the standard solo pull rule.
pub const STANDARD_ENEMY_LEVEL_ADVANTAGE: u32 = 2;

/// Shared level limit only; the caller retains resource, rank and threat checks.
pub fn standard_enemy_level_allowed(player: u32, enemy: u32) -> bool {
    enemy <= player.saturating_add(STANDARD_ENEMY_LEVEL_ADVANTAGE)
}

/// Ratio multiplier for known durability damage. A world reset clears the
/// authoritative `observed` condition; an absent or invalid observation is
/// neutral. Count broken items, or the lowest valid durability, whichever
/// indicates greater risk, so one broken item is not counted twice.
pub fn equipment_pressure_multiplier(condition: EquipmentCondition) -> f32 {
    if !condition.observed {
        return 1.0;
    }
    let broken_pressure = f32::from(condition.broken_items.min(4)) * 0.1;
    let lowest_pressure = condition
        .lowest_durability_percent
        .filter(|&percent| percent <= 100)
        .map_or(0.0, |percent| {
            f32::from(25_u8.saturating_sub(percent)) * 0.004
        });
    1.0 + broken_pressure.max(lowest_pressure)
}

/// Stock rank evidence is static by creature entry, not a guess from name,
/// health, level, or observed combat behavior. Unmapped entries, normal and
/// rare creatures retain neutral pressure. No dungeon-boss inference.
pub fn creature_rank_pressure_multiplier(entry: u32) -> f32 {
    match creature_rank(entry) {
        Some(CreatureRank::Elite) => 2.5,
        Some(CreatureRank::RareElite) => 3.0,
        Some(CreatureRank::WorldBoss) => 5.0,
        Some(CreatureRank::Normal | CreatureRank::Rare) | None => 1.0,
    }
}

/// The existing solo-ranged profile also governs pack-specific survival
/// rules. Keep the same classifier instead of duplicating the class list.
pub fn solo_ranged_profile(class_id: Option<u8>, solo: bool) -> bool {
    solo && matches!(class_id, Some(3 | 5 | 8 | 9))
}

/// Preserve the existing solo-ranged pressure adjustment exactly.
pub fn class_pressure_multiplier(class_id: Option<u8>, solo: bool) -> f32 {
    if solo_ranged_profile(class_id, solo) {
        1.15
    } else {
        1.0
    }
}

/// Add modest pressure only where class *and* the observed active talent tree
/// establish a caster hybrid not already covered by the ranged profile.
/// No assumed class abilities, mitigation bonuses, or spec from a name.
pub fn observed_class_pressure_multiplier(capabilities: &CapabilityState, solo: bool) -> f32 {
    let existing = class_pressure_multiplier(capabilities.class_id, solo);
    if existing != 1.0 {
        return existing;
    }
    if solo
        && matches!(
            (capabilities.class_id, capabilities.specialization_tree),
            (Some(7 | 11), Some(0 | 2))
        )
    {
        1.08
    } else {
        1.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equipment_pressure_is_bounded_and_missing_or_invalid_evidence_is_neutral() {
        let condition = |observed, lowest_durability_percent, broken_items| EquipmentCondition {
            observed,
            lowest_durability_percent,
            broken_items,
        };
        assert_eq!(
            equipment_pressure_multiplier(condition(false, Some(0), 10)),
            1.0
        );
        assert_eq!(equipment_pressure_multiplier(condition(true, None, 0)), 1.0);
        assert_eq!(
            equipment_pressure_multiplier(condition(true, Some(255), 0)),
            1.0
        );
        assert_eq!(
            equipment_pressure_multiplier(condition(true, Some(100), 0)),
            1.0
        );
        assert_eq!(
            equipment_pressure_multiplier(condition(true, Some(25), 0)),
            1.0
        );
        assert!(equipment_pressure_multiplier(condition(true, Some(20), 0)) > 1.0);
        // A broken item and its zero durability are not two separate failures.
        assert_eq!(
            equipment_pressure_multiplier(condition(true, Some(0), 1)),
            1.1
        );
        assert_eq!(equipment_pressure_multiplier(condition(true, None, 3)), 1.3);
        assert_eq!(
            equipment_pressure_multiplier(condition(true, Some(0), u8::MAX)),
            1.4
        );
    }

    #[test]
    fn verified_creature_rank_factors_do_not_guess_unknown_rank() {
        for (entry, expected) in [
            (6, 1.0),     // verified normal
            (61, 1.0),    // verified rare
            (193, 2.5),   // verified elite
            (601, 3.0),   // verified rare elite
            (929, 5.0),   // verified world boss
            (19833, 1.0), // source rank unknown
            (0, 1.0),     // no mapped entry
        ] {
            assert_eq!(
                creature_rank_pressure_multiplier(entry),
                expected,
                "entry {entry}"
            );
        }
    }

    #[test]
    fn class_and_observed_spec_are_neutral_when_unknown_or_not_solo() {
        for (class_id, specialization_tree, expected) in [
            (None, None, 1.0),
            (Some(1), Some(0), 1.0),
            (Some(5), Some(2), 1.15),
            (Some(8), Some(0), 1.15),
            (Some(7), Some(0), 1.08),
            (Some(7), Some(1), 1.0),
            (Some(11), Some(2), 1.08),
            (Some(11), None, 1.0),
            (Some(255), Some(0), 1.0),
        ] {
            let capabilities = CapabilityState {
                class_id,
                specialization_tree,
                ..Default::default()
            };
            assert_eq!(
                observed_class_pressure_multiplier(&capabilities, true),
                expected
            );
            assert_eq!(
                observed_class_pressure_multiplier(&capabilities, false),
                1.0
            );
        }
    }
}
