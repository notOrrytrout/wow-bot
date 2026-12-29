use wow_domain::{EntityId, percentage::whole_percent};
use wow_state::{Snapshot, entities::EntityKind};

const CLUSTER_RADIUS_YARDS: f32 = 18.;

/// Apply survival limits to an optional pull, not to a defensive response.
/// Intent, target authorization, range, and spell validation stay with callers.
pub fn voluntary_pull_is_safe(snapshot: &Snapshot, target: EntityId) -> bool {
    voluntary_pull_rejection(snapshot, target).is_none()
}

/// The same optional-pull gate, with the first known rejection reason.
pub fn voluntary_pull_rejection(snapshot: &Snapshot, target: EntityId) -> Option<&'static str> {
    voluntary_pull_rejection_with_level_rule(
        snapshot,
        target,
        crate::risk::encounter_power::standard_enemy_level_allowed,
    )
}

pub(crate) fn voluntary_pull_is_safe_with_level_rule(
    snapshot: &Snapshot,
    target: EntityId,
    level_eligible: impl FnOnce(u32, u32) -> bool,
) -> bool {
    voluntary_pull_rejection_with_level_rule(snapshot, target, level_eligible).is_none()
}

fn voluntary_pull_rejection_with_level_rule(
    snapshot: &Snapshot,
    target: EntityId,
    level_eligible: impl FnOnce(u32, u32) -> bool,
) -> Option<&'static str> {
    let state = &snapshot.state;
    if super::engagement::pve_target_explicitly_disqualified(state, target) {
        return Some("pve_target_disqualified");
    }
    let Some(target) = state.entities.0.get(&target) else {
        return Some("target_missing");
    };
    if target.kind != EntityKind::Unit
        || target.is_dead()
        || super::engagement::is_attacking_player_or_group(snapshot, target.id)
    {
        return Some("target_not_optional_living_unit");
    }
    let Some(player_position) = state.control.active_position(state.position.player) else {
        return Some("player_position_missing");
    };
    let Some(target_position) = target.position else {
        return Some("target_position_missing");
    };
    if target_position.map != player_position.map
        || !target_position.point.is_finite()
        || !player_position.point.is_finite()
    {
        return Some("invalid_position_or_map");
    }
    use crate::risk::ground_effects::{GroundEffectRisk, observed_hostile_ground_effects};
    // Do not voluntarily begin a pull while standing in confirmed hostile
    // ground danger. Unknown evidence alone does not change pull eligibility;
    // the target and subsequent movement remain subject to their own checks.
    if observed_hostile_ground_effects(snapshot, wow_domain::time::Millis::wall_clock_now().0)
        .position_risk(player_position)
        == GroundEffectRisk::Intersects
    {
        return Some("hostile_ground_effect");
    }
    let player = state
        .session
        .character_guid
        .and_then(|id| state.entities.0.get(&EntityId(id)));
    let percentage = |value: (u32, u32)| whole_percent(value.0, value.1);
    let health = player.and_then(|player| player.health).and_then(percentage);
    let mana = player
        .filter(|player| player.power_type == Some(0))
        .and_then(|player| player.power)
        .and_then(percentage);
    let level_ineligible = matches!(
        (player.and_then(|player| player.level), target.level),
        (Some(player), Some(target)) if !level_eligible(player, target)
    );
    if level_ineligible {
        return Some("target_level_too_high");
    }
    if health.is_some_and(|health| health < 45) {
        return Some("health_below_pull_reserve");
    }
    if mana.is_some_and(|mana| mana < 20) {
        return Some("mana_below_pull_reserve");
    }
    use crate::risk::encounter_power::{
        creature_rank_pressure_multiplier, equipment_pressure_multiplier,
        observed_class_pressure_multiplier,
    };
    let condition = state.inventory.equipment_condition;
    // A known broken item is a reason to defer optional work. Unknown
    // durability is not evidence of breakage and must leave legacy behavior intact.
    if condition.observed && condition.broken_items > 0 {
        return Some("broken_equipment");
    }
    let equipment_pressure = equipment_pressure_multiplier(condition);
    let nearby_support = observed_nearby_group_support(snapshot, player_position, target_position);
    let class_pressure =
        observed_class_pressure_multiplier(&state.capabilities, nearby_support == 0.);
    let target_rank_pressure = creature_rank_pressure_multiplier(target.entry);
    if target_rank_pressure > 1. {
        // Only an observed level advantage or confirmed, nearby living group
        // support can justify discretionary work against an elevated-rank unit.
        // Static rank alone does not grant pull authority or bypass the caller's
        // existing level rule (including the named-grind rule).
        let Some((player_level, target_level)) = player
            .and_then(|player| player.level)
            .zip(target.level)
            .filter(|(player, target)| *player > 0 && *target > 0)
        else {
            return Some("rank_level_evidence_missing");
        };
        let pressure =
            target_level as f32 * target_rank_pressure * equipment_pressure * class_pressure;
        if pressure > player_level as f32 + nearby_support {
            return Some("rank_pressure_exceeds_support");
        }
    }
    let mut ranked_neighbor = false;
    let clustered = state
        .entities
        .0
        .values()
        .filter(|other| {
            other.id != target.id
                && other.kind == EntityKind::Unit
                && other.hostile
                && !other.is_dead()
                && other.position.is_some_and(|position| {
                    position.map == target_position.map
                        && position.point.is_finite()
                        && position.point.distance(target_position.point) <= CLUSTER_RADIUS_YARDS
                })
        })
        .take(3)
        .inspect(|other| ranked_neighbor |= creature_rank_pressure_multiplier(other.entry) > 1.)
        .count();
    if ranked_neighbor
        || (clustered > 0
            && (target_rank_pressure > 1. || equipment_pressure > 1. || class_pressure > 1.))
    {
        return Some("ranked_or_pressure_cluster");
    }
    // A single elevated-rank or deteriorated-equipment encounter needs the
    // same reserves as one nearby hostile, not a new or weaker threshold.
    let clustered = clustered.max(usize::from(
        target_rank_pressure > 1. || equipment_pressure > 1.,
    ));
    (!(clustered == 0
        || (clustered == 1
            && health.is_none_or(|health| health >= 85)
            && mana.is_none_or(|mana| mana >= 60))))
    .then_some("cluster_or_resource_reserve")
}

/// Count only finite, observed nearby living player support. An online roster
/// entry alone cannot lend strength; cap the contribution to four party peers
/// even when the roster is a raid. Health proportion discounts known injuries.
fn observed_nearby_group_support(
    snapshot: &Snapshot,
    player_position: wow_domain::WorldPosition,
    target_position: wow_domain::WorldPosition,
) -> f32 {
    let state = &snapshot.state;
    if state.group.lifecycle != wow_state::group::GroupLifecycle::Active
        || state.group.roster_identity.is_none()
    {
        return 0.;
    }
    let mut counted_peers = std::collections::BTreeSet::new();
    crate::group::state::online_members_except(snapshot, state.session.character_guid.map(EntityId))
        .filter(|id| counted_peers.insert(*id))
        .filter_map(|id| {
            let peer = state.entities.0.get(&id)?;
            let position = peer.position?;
            let level = peer.level.filter(|level| *level > 0)?;
            let (health, maximum) = peer.health?;
            if peer.kind != EntityKind::Player
                || health == 0
                || maximum == 0
                || health > maximum
                || position.map != player_position.map
                || !position.point.is_finite()
                || position.point.distance(player_position.point) > CLUSTER_RADIUS_YARDS
                || position.point.distance(target_position.point) > CLUSTER_RADIUS_YARDS
            {
                return None;
            }
            Some(level as f32 * health as f32 / maximum as f32)
        })
        .take(4)
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::{Vec3, WorldPosition};
    use wow_state::{
        AuthoritativeState,
        entities::EntityState,
        group::{GroupLifecycle, GroupMember},
        inventory::EquipmentCondition,
    };

    fn position(map: u32, x: f32) -> WorldPosition {
        WorldPosition {
            map,
            point: Vec3::new(x, 0., 0.),
            orientation: 0.,
        }
    }

    fn fixture(entry: u32, player_level: u32, target_level: u32) -> AuthoritativeState {
        let mut state = AuthoritativeState::default();
        let player = EntityId(1);
        state.session.character_guid = Some(player.0);
        state.position.player = Some(position(1, 0.));
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                position: state.position.player,
                level: Some(player_level),
                health: Some((100, 100)),
                power: Some((100, 100)),
                power_type: Some(0),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            EntityId(2),
            EntityState {
                id: EntityId(2),
                kind: EntityKind::Unit,
                entry,
                level: Some(target_level),
                position: Some(position(1, 5.)),
                hostile: true,
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        state
    }

    fn safe(state: &AuthoritativeState) -> bool {
        voluntary_pull_is_safe(&Snapshot::from_state(state), EntityId(2))
    }

    #[test]
    fn standard_pull_level_limit_still_allows_two_higher_and_rejects_three() {
        for (player, enemy, allowed) in [
            (1, 2, true),
            (1, 3, true),
            (1, 4, false),
            (60, 62, true),
            (60, 63, false),
            (u32::MAX - 1, u32::MAX, true),
        ] {
            let state = fixture(6, player, enemy);
            assert_eq!(safe(&state), allowed, "{player} vs {enemy}");
        }
        let equal = fixture(6, 1, 2);
        assert!(!voluntary_pull_is_safe_with_level_rule(
            &Snapshot::from_state(&equal),
            EntityId(2),
            |player, target| target <= player
        ));
    }

    #[test]
    fn confirmed_rank_raises_optional_risk_without_a_blanket_elite_veto() {
        // Catalog entries: Normal (6), Rare (61), Elite (193), RareElite (601), WorldBoss (929).
        for entry in [0, 6, 61] {
            assert!(safe(&fixture(entry, 10, 10)));
        }
        for entry in [193, 601, 929] {
            assert!(!safe(&fixture(entry, 10, 10)));
        }
        let mut lower_elite = fixture(193, 40, 10);
        assert!(safe(&lower_elite));
        lower_elite.entities.0.get_mut(&EntityId(1)).unwrap().health = Some((74, 100));
        assert!(!safe(&lower_elite));
        lower_elite.entities.0.get_mut(&EntityId(1)).unwrap().health = Some((85, 100));
        assert!(safe(&lower_elite));
        assert!(
            !voluntary_pull_is_safe_with_level_rule(
                &Snapshot::from_state(&lower_elite),
                EntityId(2),
                |player, target| target >= player
            ),
            "rank evidence cannot override named-grind eligibility"
        );
    }

    #[test]
    fn only_observed_nearby_healthy_group_support_can_reduce_rank_pressure() {
        let mut state = fixture(193, 10, 10);
        state.group.lifecycle = GroupLifecycle::Active;
        state.group.roster_identity = Some((EntityId(90), 1));
        for id in [3, 4] {
            state.group.members.push(GroupMember {
                entity: EntityId(id),
                online: true,
                ..Default::default()
            });
        }
        assert!(!safe(&state), "roster alone is not nearby strength");
        for id in [3, 4] {
            state.entities.0.insert(
                EntityId(id),
                EntityState {
                    id: EntityId(id),
                    kind: EntityKind::Player,
                    level: Some(10),
                    health: Some((100, 100)),
                    position: Some(position(1, 3.)),
                    ..Default::default()
                },
            );
        }
        assert!(safe(&state));
        let member = state.group.members[0].clone();
        let original_members = state.group.members.clone();
        state.group.members = vec![member.clone(), member.clone(), member];
        assert!(!safe(&state), "one observed peer cannot count as several");
        state.group.members = original_members;
        state.entities.0.get_mut(&EntityId(3)).unwrap().health = Some((0, 100));
        assert!(!safe(&state));
        state.entities.0.get_mut(&EntityId(3)).unwrap().health = Some((100, 100));
        state.entities.0.get_mut(&EntityId(4)).unwrap().position = Some(position(2, 3.));
        assert!(!safe(&state));
        state.entities.0.get_mut(&EntityId(4)).unwrap().position = Some(position(1, 100.));
        assert!(!safe(&state));
    }

    #[test]
    fn confirmed_condition_defers_optional_pulls_unknown_does_not() {
        let mut state = fixture(6, 10, 10);
        state.inventory.equipment_condition = EquipmentCondition {
            observed: false,
            lowest_durability_percent: Some(0),
            broken_items: 1,
        };
        assert!(safe(&state), "unconfirmed condition is neutral");
        state.inventory.equipment_condition.observed = true;
        assert!(
            !safe(&state),
            "repair known breakage before optional combat"
        );
        state.inventory.equipment_condition = EquipmentCondition {
            observed: true,
            lowest_durability_percent: Some(10),
            broken_items: 0,
        };
        state.entities.0.get_mut(&EntityId(1)).unwrap().health = Some((74, 100));
        assert!(!safe(&state));
        state.entities.0.get_mut(&EntityId(1)).unwrap().health = Some((85, 100));
        assert!(safe(&state));
    }

    #[test]
    fn optional_pulls_yield_only_to_confirmed_ground_hazard_at_the_player() {
        let mut state = fixture(6, 10, 10);
        state.session.in_world = true;
        let now = wow_domain::time::Millis::wall_clock_now().0;
        let mut effect = wow_state::ground_effects::GroundEffectObservation {
            caster: EntityId(2),
            spell_id: 5740, // catalogued harmful Rain of Fire
            position: position(1, 0.),
            radius_yards: 2.,
            damage: None,
            ticks: None,
            server_cast_time_ms: None,
            observed_at_ms: now,
            expires_at_ms: None,
        };
        let effect_id = EntityId(40);
        let entity = EntityState {
            id: effect_id,
            position: Some(effect.position),
            ground_effect: Some(Box::new(effect.clone())),
            ..Default::default()
        };
        state.entities.0.insert(effect_id, entity);
        assert!(!safe(&state));
        effect.spell_id = u32::MAX;
        state.entities.0.get_mut(&effect_id).unwrap().ground_effect =
            Some(Box::new(effect.clone()));
        assert!(safe(&state), "unknown spell evidence remains neutral");
        effect.spell_id = 5740;
        effect.position = position(1, 5.);
        state.entities.0.get_mut(&effect_id).unwrap().ground_effect =
            Some(Box::new(effect.clone()));
        assert!(
            safe(&state),
            "the distant target is not the current player location"
        );
        effect.position = position(1, 0.);
        effect.observed_at_ms =
            now.saturating_sub(crate::risk::ground_effects::GROUND_EFFECT_MAX_AGE_MS + 10_000);
        state.entities.0.get_mut(&effect_id).unwrap().ground_effect = Some(Box::new(effect));
        assert!(
            safe(&state),
            "stale ground evidence does not establish active danger"
        );
    }

    #[test]
    fn supported_class_and_ranked_neighbor_only_tighten_optional_cluster_safety() {
        let mut state = fixture(6, 10, 10);
        state.entities.0.insert(
            EntityId(3),
            EntityState {
                id: EntityId(3),
                kind: EntityKind::Unit,
                entry: 6,
                hostile: true,
                position: Some(position(1, 5. + CLUSTER_RADIUS_YARDS)),
                ..Default::default()
            },
        );
        let player = state.entities.0.get_mut(&EntityId(1)).unwrap();
        player.health = Some((85, 100));
        player.power = Some((60, 100));
        assert!(
            safe(&state),
            "keep the existing inclusive cluster boundary and healthy reserves"
        );
        state.capabilities.class_id = Some(8);
        assert!(
            !safe(&state),
            "observed solo ranged pressure discourages optional packs"
        );
        state.capabilities.class_id = None;
        state.entities.0.get_mut(&EntityId(3)).unwrap().entry = 193;
        assert!(!safe(&state));
        state.entities.0.get_mut(&EntityId(3)).unwrap().position =
            Some(position(1, 5. + CLUSTER_RADIUS_YARDS + 0.01));
        assert!(safe(&state));
        state.entities.0.get_mut(&EntityId(2)).unwrap().target = Some(EntityId(1));
        assert!(
            !safe(&state),
            "ordinary pulling must never take over an observed direct attacker"
        );
        assert!(super::super::engagement::is_attacking_player_or_group(
            &Snapshot::from_state(&state),
            EntityId(2)
        ));
    }
}
