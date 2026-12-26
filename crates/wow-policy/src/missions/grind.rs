use wow_domain::{EntityId, distance::Yards};
use wow_state::{
    Snapshot,
    entities::{EntityKind, EntityState, FactionReaction},
};

/// Keep voluntary Grind pulls within the legacy bounded observation horizon.
pub const GRIND_TARGET_MAX_DISTANCE_YARDS: f32 = 400.0;

/// Resolve the current observed creature name first. A missing or empty
/// observation may use the existing stock name catalog for that exact entry.
pub fn observed_grind_creature_name(entity: &EntityState) -> Option<&str> {
    entity
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .or_else(|| {
            wow_infra::world_knowledge::embedded_azerothcore_catalog().creature_name(entity.entry)
        })
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

/// An explicit named mission never uses partial/fuzzy matching.
pub fn named_grind_creature_matches(entity: &EntityState, creature: &str) -> bool {
    let creature = creature.trim();
    !creature.is_empty()
        && observed_grind_creature_name(entity)
            .is_some_and(|name| name.eq_ignore_ascii_case(creature))
}

/// Select the nearest safe exact-name creature for an explicit named Grind.
pub fn select_named_grind_target(snapshot: &Snapshot, creature: &str) -> Option<EntityId> {
    select_named_grind_target_matching(snapshot, creature, |_| true)
}

/// Named Grind requires a target at or above the player level when both are known.
/// The caller provides the explicit name and any additional eligibility checks.
pub fn select_named_grind_target_matching(
    snapshot: &Snapshot,
    creature: &str,
    eligible: impl Fn(&EntityState) -> bool,
) -> Option<EntityId> {
    if creature.trim().is_empty() {
        return None;
    }
    select_grind_target_with_safety(
        snapshot,
        GRIND_TARGET_MAX_DISTANCE_YARDS,
        eligible,
        |snapshot, target| {
            snapshot
                .state
                .entities
                .0
                .get(&target)
                .is_some_and(|entity| {
                    if !entity.hostile && entity.faction_reaction == FactionReaction::Neutral {
                        named_neutral_grind_target_is_eligible(snapshot, creature, target)
                    } else {
                        named_grind_creature_matches(entity, creature)
                            && named_pull_is_safe(snapshot, target)
                    }
                })
        },
    )
}

fn named_pull_is_safe(snapshot: &Snapshot, target: EntityId) -> bool {
    crate::combat::pull::voluntary_pull_is_safe_with_level_rule(
        snapshot,
        target,
        |player, target| target >= player,
    )
}

// Explicit stock UNIT_FIELD_FLAGS evidence is required for the new neutral
// exception. Reject nonattackable, player-controlled, not-attackable-1,
// immunity-to-player/NPC, pet combat, PvP, nonattackable-2, already engaged,
// taxi, possessed, not selectable, and damage-immune flags.
const INVALID_NEUTRAL_GRIND_FLAGS: u32 = 0x0000_0002
    | 0x0000_0008
    | 0x0000_0080
    | 0x0000_0100
    | 0x0000_0200
    | 0x0000_0800
    | 0x0000_1000
    | 0x0001_0000
    | 0x0008_0000
    | 0x0010_0000
    | 0x0100_0000
    | 0x0200_0000
    | 0x8000_0000;

/// Shared selection/final-validation predicate for a deliberately named
/// neutral PvE creature. This is not general attack permission: the caller
/// must own a current nonempty named Grind mission and ordinary combat rights.
/// A neutral reaction alone is not sufficient evidence of attackability.
pub fn named_neutral_grind_target_is_eligible(
    snapshot: &Snapshot,
    creature: &str,
    target: EntityId,
) -> bool {
    let state = &snapshot.state;
    let Some(player) = state
        .session
        .character_guid
        .filter(|id| *id != 0)
        .map(EntityId)
    else {
        return false;
    };
    let Some((local, entity)) = state
        .entities
        .0
        .get(&player)
        .zip(state.entities.0.get(&target))
    else {
        return false;
    };
    // The new neutral authority exception requires an observed living player
    // and both real levels. Existing generic/hostile pulls retain their older
    // behavior for unknown levels and resource observations.
    if local.id != player
        || local.kind != EntityKind::Player
        || !local
            .health
            .is_some_and(|(current, maximum)| current > 0 && current <= maximum)
        || !local
            .level
            .zip(entity.level)
            .is_some_and(|(player, target)| player > 0 && target > 0 && target >= player)
        || !state.session.in_world
        || player_is_engaged(snapshot)
        || state.control.mover.is_some()
        || target.0 == 0
        || target == player
        || entity.id != target
        || entity.entry == 0
        || entity.kind != EntityKind::Unit
        || entity.hostile
        || entity.faction_reaction != FactionReaction::Neutral
        || !entity
            .health
            .is_some_and(|(current, maximum)| current > 0 && current <= maximum)
        || !entity
            .unit_flags
            .is_some_and(|flags| flags & INVALID_NEUTRAL_GRIND_FLAGS == 0)
        || entity.npc_flags.is_some_and(|flags| flags != 0)
        || entity.interactable
        || entity.summoned_by.is_some()
        || state.pet.guid == Some(target)
        || !named_grind_creature_matches(entity, creature)
    {
        return false;
    }
    let Some(distance) = state
        .position
        .player
        .zip(entity.position)
        .and_then(|(from, to)| Yards::between_world(from, to))
    else {
        return false;
    };
    distance.0 <= GRIND_TARGET_MAX_DISTANCE_YARDS && named_pull_is_safe(snapshot, target)
}

/// Reuse the same observed-hostile and voluntary-pull checks within a caller's local envelope.
pub fn select_grind_target(
    snapshot: &Snapshot,
    max_distance: f32,
    eligible: impl Fn(&wow_state::entities::EntityState) -> bool,
) -> Option<EntityId> {
    select_grind_target_with_safety(
        snapshot,
        max_distance,
        |unit| unit.hostile && eligible(unit),
        crate::combat::pull::voluntary_pull_is_safe,
    )
}

fn select_grind_target_with_safety(
    snapshot: &Snapshot,
    max_distance: f32,
    eligible: impl Fn(&wow_state::entities::EntityState) -> bool,
    pull_is_safe: impl Fn(&Snapshot, EntityId) -> bool,
) -> Option<EntityId> {
    if !max_distance.is_finite() || max_distance < 0. || player_is_engaged(snapshot) {
        return None;
    }

    let player_id = snapshot.state.session.character_guid.map(EntityId)?;
    snapshot.state.entities.0.get(&player_id)?;
    let player_position = snapshot
        .state
        .control
        .active_position(snapshot.state.position.player)?;
    if !player_position.point.is_finite() {
        return None;
    }

    crate::selection::nearest_entity_id(
        snapshot
            .state
            .entities
            .0
            .values()
            .filter(|entity| {
                entity.id != player_id
                    && entity.kind == EntityKind::Unit
                    && (entity.hostile
                        || entity.faction_reaction == wow_state::entities::FactionReaction::Neutral)
                    && !entity.is_dead()
                    && eligible(entity)
            })
            .filter_map(|target| {
                let position = target.position?;
                let Yards(distance) = Yards::between_world(player_position, position)?;
                if distance > max_distance {
                    return None;
                }
                if !pull_is_safe(snapshot, target.id) {
                    return None;
                }
                Some((target.id, distance))
            }),
    )
}

fn player_is_engaged(snapshot: &Snapshot) -> bool {
    let player = snapshot.state.session.character_guid.map(EntityId);
    player
        .and_then(|id| snapshot.state.entities.0.get(&id))
        .and_then(wow_state::entities::EntityState::in_combat)
        == Some(true)
        || crate::combat::engagement::survival_attacker(snapshot).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::{Vec3, WorldPosition};
    use wow_state::{AuthoritativeState, entities::EntityState};

    fn position(x: f32) -> WorldPosition {
        WorldPosition {
            map: 1,
            point: Vec3::new(x, 0.0, 0.0),
            orientation: 0.0,
        }
    }

    fn snapshot() -> (AuthoritativeState, EntityId) {
        let player_id = EntityId(1);
        let mut state = AuthoritativeState::default();
        state.session.character_guid = Some(player_id.0);
        state.position.player = Some(position(0.0));
        state.entities.0.insert(
            player_id,
            EntityState {
                id: player_id,
                kind: EntityKind::Player,
                health: Some((100, 100)),
                power: Some((100, 100)),
                power_type: Some(0),
                level: Some(10),
                ..Default::default()
            },
        );
        (state, player_id)
    }

    fn hostile(state: &mut AuthoritativeState, id: u64, name: &str, x: f32) -> EntityId {
        let id = EntityId(id);
        state.entities.0.insert(
            id,
            EntityState {
                id,
                entry: 100,
                kind: EntityKind::Unit,
                name: Some(name.into()),
                position: Some(position(x)),
                health: Some((100, 100)),
                level: Some(10),
                hostile: true,
                ..Default::default()
            },
        );
        id
    }

    #[test]
    fn large_health_counters_preserve_the_low_health_boundary() {
        let (mut state, player) = snapshot();
        let target = hostile(&mut state, 2, "Wolf", 7.0);
        state.entities.0.get_mut(&player).unwrap().health = Some((400_000_000, 4_000_000_000));
        assert_eq!(
            select_named_grind_target(&Snapshot::from_state(&state), "Wolf"),
            None
        );
        state.entities.0.get_mut(&player).unwrap().health = Some((1_800_000_000, 4_000_000_000));
        assert_eq!(
            select_named_grind_target(&Snapshot::from_state(&state), "Wolf"),
            Some(target)
        );
    }

    #[test]
    fn selects_nearest_exact_name_and_breaks_equal_distance_by_id() {
        let (mut state, _) = snapshot();
        let farther = hostile(&mut state, 3, "Wolf", 50.0);
        let nearer_high_id = hostile(&mut state, 9, "wolf", 30.0);
        let nearer_low_id = hostile(&mut state, 2, "WOLF", -30.0);
        hostile(&mut state, 1_000, "Dire Wolf", 1.0);
        let snapshot = Snapshot::from_state(&state);

        assert_eq!(
            select_named_grind_target(&snapshot, " Wolf "),
            Some(nearer_low_id)
        );
        assert_ne!(nearer_high_id, farther);
    }

    #[test]
    fn rejects_missing_position_wrong_map_non_finite_or_distant_targets() {
        let (mut state, _) = snapshot();
        let missing_position = hostile(&mut state, 2, "Wolf", 10.0);
        state
            .entities
            .0
            .get_mut(&missing_position)
            .unwrap()
            .position = None;
        let horizon_target = hostile(&mut state, 3, "Wolf", 400.0);
        let distant = hostile(&mut state, 6, "Wolf", 401.0);
        let wrong_map = hostile(&mut state, 4, "Wolf", 5.0);
        state
            .entities
            .0
            .get_mut(&wrong_map)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .map = 2;
        let non_finite = hostile(&mut state, 5, "Wolf", f32::NAN);
        assert_eq!(
            select_named_grind_target(&Snapshot::from_state(&state), "Wolf"),
            Some(horizon_target),
            "the legacy 400-yard observation boundary is inclusive"
        );

        state.entities.0.remove(&horizon_target);
        state.entities.0.remove(&distant);
        state.entities.0.remove(&wrong_map);
        state.entities.0.remove(&non_finite);
        assert!(select_named_grind_target(&Snapshot::from_state(&state), "Wolf").is_none());
    }

    #[test]
    fn rejects_dead_player_non_hostile_and_below_level_targets_but_allows_unknown_level() {
        let (mut state, player) = snapshot();
        let dead = hostile(&mut state, 2, "Wolf", 2.0);
        state.entities.0.get_mut(&dead).unwrap().health = Some((0, 100));
        let too_low = hostile(&mut state, 3, "Wolf", 3.0);
        state.entities.0.get_mut(&too_low).unwrap().level = Some(9);
        let non_hostile = hostile(&mut state, 4, "Wolf", 4.0);
        state.entities.0.get_mut(&non_hostile).unwrap().hostile = false;
        let player_entity = EntityId(5);
        state.entities.0.insert(
            player_entity,
            EntityState {
                id: player_entity,
                kind: EntityKind::Player,
                name: Some("Wolf".into()),
                position: Some(position(5.0)),
                health: Some((100, 100)),
                hostile: true,
                ..Default::default()
            },
        );
        assert!(select_named_grind_target(&Snapshot::from_state(&state), "Wolf").is_none());

        state.entities.0.remove(&non_hostile);
        state.entities.0.remove(&player_entity);
        state.entities.0.remove(&dead);
        state.entities.0.get_mut(&player).unwrap().level = None;
        assert_eq!(
            select_named_grind_target(&Snapshot::from_state(&state), "Wolf"),
            Some(too_low),
            "missing player level leaves the relative-level rule unapplied"
        );

        state.entities.0.get_mut(&too_low).unwrap().level = None;
        assert_eq!(
            select_named_grind_target(&Snapshot::from_state(&state), "Wolf"),
            Some(too_low),
            "unknown target level is allowed; entity rank is not available to infer"
        );
    }

    #[test]
    fn named_grind_accepts_equal_and_higher_levels_without_changing_generic_pulls() {
        let (mut state, _) = snapshot();
        let target = hostile(&mut state, 2, "Wolf", 30.0);
        for (level, named_eligible, generic_eligible) in [
            (9, false, true),
            (10, true, true),
            (11, true, true),
            (13, true, false),
        ] {
            state.entities.0.get_mut(&target).unwrap().level = Some(level);
            let snapshot = Snapshot::from_state(&state);
            assert_eq!(
                select_named_grind_target(&snapshot, "Wolf"),
                named_eligible.then_some(target),
                "named grind at level {level}"
            );
            assert_eq!(
                select_grind_target(&snapshot, GRIND_TARGET_MAX_DISTANCE_YARDS, |_| true),
                generic_eligible.then_some(target),
                "generic pull at level {level}"
            );
        }
    }

    #[test]
    fn rejects_low_health_or_mana_and_allows_unknown_health_and_mana() {
        let (mut state, player) = snapshot();
        let target = hostile(&mut state, 2, "Wolf", 2.0);
        state.entities.0.get_mut(&player).unwrap().health = Some((44, 100));
        assert!(select_named_grind_target(&Snapshot::from_state(&state), "Wolf").is_none());
        state.entities.0.get_mut(&player).unwrap().health = Some((100, 100));
        state.entities.0.get_mut(&player).unwrap().power = Some((19, 100));
        assert!(select_named_grind_target(&Snapshot::from_state(&state), "Wolf").is_none());
        state.entities.0.get_mut(&player).unwrap().power = None;
        assert_eq!(
            select_named_grind_target(&Snapshot::from_state(&state), "Wolf"),
            Some(target)
        );
    }

    #[test]
    fn rejects_unsafe_cluster_and_requires_more_reserves_for_small_cluster() {
        let (mut state, player) = snapshot();
        let target = hostile(&mut state, 2, "Wolf", 4.0);
        hostile(&mut state, 3, "Boar", 5.0);
        hostile(&mut state, 4, "Boar", 6.0);
        hostile(&mut state, 5, "Boar", 7.0);
        let snapshot = Snapshot::from_state(&state);
        assert!(select_named_grind_target(&snapshot, "Wolf").is_none());

        state.entities.0.remove(&EntityId(5));
        state.entities.0.remove(&EntityId(4));
        state.entities.0.get_mut(&player).unwrap().health = Some((84, 100));
        assert!(select_named_grind_target(&Snapshot::from_state(&state), "Wolf").is_none());
        state.entities.0.get_mut(&player).unwrap().health = Some((85, 100));
        state.entities.0.get_mut(&player).unwrap().power = Some((59, 100));
        assert!(select_named_grind_target(&Snapshot::from_state(&state), "Wolf").is_none());
        state.entities.0.get_mut(&player).unwrap().power = Some((60, 100));
        assert_eq!(
            select_named_grind_target(&Snapshot::from_state(&state), "Wolf"),
            Some(target)
        );
    }

    #[test]
    fn grind_does_not_take_over_engaged_or_self_defense_combat() {
        let (mut state, player) = snapshot();
        hostile(&mut state, 2, "Wolf", 2.0);
        state.entities.0.get_mut(&player).unwrap().unit_flags = Some(0x0008_0000);
        assert!(select_named_grind_target(&Snapshot::from_state(&state), "Wolf").is_none());

        state.entities.0.get_mut(&player).unwrap().unit_flags = Some(0);
        let attacker = hostile(&mut state, 3, "Boar", 2.0);
        state.entities.0.get_mut(&attacker).unwrap().target = Some(player);
        assert!(select_named_grind_target(&Snapshot::from_state(&state), "Wolf").is_none());
    }

    #[test]
    fn named_neutral_selection_and_authority_share_exact_current_evidence() {
        let (mut state, player) = snapshot();
        state.session.in_world = true;
        let target = hostile(&mut state, 2, "Pig", 7.);
        let entity = state.entities.0.get_mut(&target).unwrap();
        entity.hostile = false;
        entity.faction_reaction = FactionReaction::Neutral;
        entity.unit_flags = Some(0);
        let selected = |state: &AuthoritativeState, name| {
            select_named_grind_target(&Snapshot::from_state(state), name)
        };
        let eligible = |state: &AuthoritativeState, name| {
            named_neutral_grind_target_is_eligible(&Snapshot::from_state(state), name, target)
        };
        assert_eq!(
            select_grind_target(&Snapshot::from_state(&state), 80., |_| true),
            None,
            "ordinary field travel requires a hostile target"
        );
        assert_eq!(selected(&state, " pig "), Some(target));
        assert!(eligible(&state, "Pig"));
        for name in ["", "boar", "Dire Pig"] {
            assert_eq!(selected(&state, name), None);
            assert!(!eligible(&state, name));
        }
        state.entities.0.get_mut(&target).unwrap().level = Some(9);
        assert_eq!(selected(&state, "Pig"), None);
        assert!(!eligible(&state, "Pig"));
        state.entities.0.get_mut(&target).unwrap().level = Some(10);
        state.entities.0.get_mut(&player).unwrap().health = Some((44, 100));
        assert_eq!(selected(&state, "Pig"), None);
        assert!(!eligible(&state, "Pig"));
        state.entities.0.get_mut(&player).unwrap().health = Some((100, 100));
        state
            .entities
            .0
            .get_mut(&target)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .map = 2;
        assert_eq!(selected(&state, "Pig"), None);
        assert!(!eligible(&state, "Pig"));
    }

    #[test]
    fn named_neutral_refuses_unknown_flags_and_nonordinary_units() {
        let (mut state, _) = snapshot();
        state.session.in_world = true;
        let target = hostile(&mut state, 2, "Pig", 7.);
        let entity = state.entities.0.get_mut(&target).unwrap();
        entity.hostile = false;
        entity.faction_reaction = FactionReaction::Neutral;
        entity.unit_flags = Some(0);
        let original = entity.clone();
        let denied = |state: &AuthoritativeState| {
            let snapshot = Snapshot::from_state(state);
            assert_eq!(select_named_grind_target(&snapshot, "Pig"), None);
            assert!(!named_neutral_grind_target_is_eligible(
                &snapshot, "Pig", target
            ));
        };
        for flags in [
            None,
            Some(0x2),
            Some(0x8),
            Some(0x80),
            Some(0x100),
            Some(0x200),
            Some(0x1000),
            Some(0x10000),
            Some(0x80000),
            Some(0x1000000),
            Some(0x2000000),
            Some(0x80000000),
        ] {
            state.entities.0.get_mut(&target).unwrap().unit_flags = flags;
            denied(&state);
        }
        state.entities.0.insert(target, original.clone());
        state.entities.0.get_mut(&target).unwrap().npc_flags = Some(1);
        denied(&state);
        state.entities.0.insert(target, original.clone());
        state.entities.0.get_mut(&target).unwrap().summoned_by = Some(EntityId(3));
        denied(&state);
        state.entities.0.insert(target, original.clone());
        state.entities.0.get_mut(&target).unwrap().health = None;
        denied(&state);
        state.entities.0.insert(target, original.clone());
        state.entities.0.get_mut(&target).unwrap().faction_reaction = FactionReaction::Unknown;
        denied(&state);
        state.entities.0.insert(target, original);
        state.pet.guid = Some(target);
        denied(&state);
    }

    #[test]
    fn exact_grind_name_uses_catalog_only_without_observed_name() {
        let mut entity = EntityState {
            entry: 6,
            ..Default::default()
        };
        let catalog = wow_infra::world_knowledge::embedded_azerothcore_catalog();
        let stock_name = catalog.creature_name(entity.entry).expect("known template");
        assert!(named_grind_creature_matches(&entity, stock_name));
        entity.name = Some("Private Pig".into());
        assert!(!named_grind_creature_matches(&entity, stock_name));
        assert!(named_grind_creature_matches(&entity, "Private Pig"));
        entity.name = Some("".into());
        assert!(named_grind_creature_matches(&entity, stock_name));
    }

    #[test]
    fn named_neutral_requires_living_local_player_and_both_real_levels() {
        let (mut state, player) = snapshot();
        state.session.in_world = true;
        let target = hostile(&mut state, 2, "Pig", 7.);
        let entity = state.entities.0.get_mut(&target).unwrap();
        entity.hostile = false;
        entity.faction_reaction = FactionReaction::Neutral;
        entity.unit_flags = Some(0);
        let local = state.entities.0[&player].clone();
        let check = |state: &AuthoritativeState, expected: bool| {
            let snapshot = Snapshot::from_state(state);
            assert_eq!(
                select_named_grind_target(&snapshot, "Pig"),
                expected.then_some(target)
            );
            assert_eq!(
                named_neutral_grind_target_is_eligible(&snapshot, "Pig", target),
                expected
            );
        };
        check(&state, true);
        state.entities.0.remove(&player);
        check(&state, false);
        state.entities.0.insert(player, local.clone());
        state.entities.0.get_mut(&player).unwrap().kind = EntityKind::Unit;
        check(&state, false);
        state.entities.0.insert(player, local.clone());
        for health in [None, Some((0, 100)), Some((10, 0)), Some((101, 100))] {
            state.entities.0.get_mut(&player).unwrap().health = health;
            check(&state, false);
        }
        state.entities.0.insert(player, local.clone());
        for level in [None, Some(0)] {
            state.entities.0.get_mut(&player).unwrap().level = level;
            check(&state, false);
        }
        state.entities.0.insert(player, local);
        for level in [None, Some(0)] {
            state.entities.0.get_mut(&target).unwrap().level = level;
            check(&state, false);
        }
        state.entities.0.get_mut(&target).unwrap().level = Some(10);
        check(&state, true);
    }
}
