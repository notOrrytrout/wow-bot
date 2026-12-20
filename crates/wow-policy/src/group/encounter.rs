use wow_domain::{EntityId, GroupRole};
use wow_state::Snapshot;
use wow_state::entities::EntityKind;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PullDecision {
    Engage,
    WaitForGroupEngagement,
    WaitForThreatDelay,
}
#[derive(Clone, Debug, Default)]
pub struct EncounterIntent {
    pub preferred_target: Option<EntityId>,
    pub allowed_targets: Vec<EntityId>,
    pub interrupt_allowed: bool,
    pub hold_threat: bool,
}
pub fn from_observed(state: &Snapshot) -> EncounterIntent {
    let target = state
        .state
        .group
        .encounter_target
        .or_else(|| observed_group_target(state));
    EncounterIntent {
        preferred_target: target,
        allowed_targets: target.into_iter().collect(),
        interrupt_allowed: target.is_some(),
        hold_threat: false,
    }
}

/// Authorize combat only for the current observed group encounter target.
/// Tanks may initiate that assigned encounter. Other roles wait until the
/// target is visibly in combat and targeting an observed online member.
pub fn pull_decision(
    state: &Snapshot,
    role: GroupRole,
    player: Option<EntityId>,
    target: EntityId,
    threat_delay_elapsed: bool,
) -> PullDecision {
    if from_observed(state).preferred_target != Some(target) {
        return PullDecision::WaitForGroupEngagement;
    }

    if role == GroupRole::Tank {
        return PullDecision::Engage;
    }

    if !is_group_engaged(state, player, target) {
        return PullDecision::WaitForGroupEngagement;
    }
    if threat_delay_elapsed {
        PullDecision::Engage
    } else {
        PullDecision::WaitForThreatDelay
    }
}

/// Confirm the assigned target is visibly fighting the player or an online
/// group member. Unknown combat or victim state cannot start the delay.
pub fn is_group_engaged(state: &Snapshot, player: Option<EntityId>, target: EntityId) -> bool {
    if from_observed(state).preferred_target != Some(target) {
        return false;
    }
    let Some(target_state) = state.state.entities.0.get(&target) else {
        return false;
    };
    let targets_group_member = target_state.target.is_some_and(|victim| {
        Some(victim) == player || crate::group::state::observed_member(state, victim)
    });
    target_state.hostile
        && !target_state.is_dead()
        && target_state.in_combat() == Some(true)
        && targets_group_member
}

/// Only already-engaged, visible PvE hostiles can be derived from a roster.
/// A member targeting a neutral or idle unit never authorizes a new pull.
pub fn observed_group_enemy(snapshot: &Snapshot, enemy: EntityId) -> bool {
    let state = &snapshot.state;
    if state.group.roster_identity.is_none()
        || state.group.lifecycle != wow_state::group::GroupLifecycle::Active
    {
        return false;
    }
    let Some(owner) = state.session.character_guid.map(EntityId) else {
        return false;
    };
    let Some(from) = state.position.player else {
        return false;
    };
    let Some(enemy) = state.entities.0.get(&enemy) else {
        return false;
    };
    let Some(to) = enemy.position else {
        return false;
    };
    let Some(victim) = enemy.target else {
        return false;
    };
    enemy.kind == EntityKind::Unit
        && enemy.hostile
        && enemy.health.is_some_and(|(hp, _)| hp > 0)
        && enemy.in_combat() == Some(true)
        && from.map == to.map
        && from.point.distance(to.point) <= 40.
        && (victim == owner || super::state::observed_member(snapshot, victim))
        && state.entities.0.get(&victim).is_some_and(|victim| {
            victim.kind == EntityKind::Player
                && victim.health.is_some_and(|(hp, _)| hp > 0)
                && victim
                    .position
                    .is_some_and(|p| p.map == from.map && p.point.is_finite())
        })
}

fn observed_group_target(snapshot: &Snapshot) -> Option<EntityId> {
    let player = snapshot.state.position.player?;
    let leader_target = snapshot
        .state
        .group
        .leader
        .filter(|leader| super::state::observed_member(snapshot, *leader))
        .and_then(|leader| snapshot.state.entities.0.get(&leader))
        .filter(|leader| {
            leader.kind == EntityKind::Player
                && leader.health.is_some_and(|(hp, _)| hp > 0)
                && leader
                    .position
                    .is_some_and(|p| p.map == player.map && p.point.is_finite())
        })
        .and_then(|leader| leader.target)
        .filter(|&enemy| observed_group_enemy(snapshot, enemy));
    leader_target.or_else(|| {
        crate::selection::nearest_entity_id(
            snapshot
                .state
                .entities
                .0
                .values()
                .filter(|enemy| observed_group_enemy(snapshot, enemy.id))
                .filter_map(|enemy| {
                    enemy
                        .position
                        .map(|to| (enemy.id, player.point.distance(to.point)))
                }),
        )
    })
}

/// The existing local interrupt pipeline still checks known spells, readiness,
/// range, facing, cooldown and per-cast deduplication at dispatch.
pub fn observed_group_cast(snapshot: &Snapshot, target: EntityId, now_ms: u64) -> bool {
    observed_group_enemy(snapshot, target)
        && snapshot
            .state
            .active_casts
            .get(&target)
            .is_some_and(|cast| {
                cast.started_at_ms <= now_ms && cast.ends_at_ms.saturating_sub(now_ms) >= 150
            })
}

/// Do not claim a threat ratio without a fresh server table and a living
/// roster member explicitly assigned as tank.
pub fn holds_for_observed_threat(
    snapshot: &Snapshot,
    role: GroupRole,
    target: EntityId,
    now_ms: u64,
) -> bool {
    if !matches!(
        role,
        GroupRole::Melee | GroupRole::Ranged | GroupRole::Support | GroupRole::Healer
    ) || !observed_group_enemy(snapshot, target)
    {
        return false;
    }
    let state = &snapshot.state;
    let player = state.session.character_guid.map(EntityId);
    let Some(player_position) = state.position.player else {
        return false;
    };
    let Some(table) = state.group.observed_threat.get(&target).filter(|table| {
        table.observed_at_ms <= now_ms
            && now_ms - table.observed_at_ms <= wow_state::group::GROUP_THREAT_MAX_AGE_MS
    }) else {
        return false;
    };
    let Some(own) = player
        .and_then(|id| table.entries_x100.get(&id))
        .copied()
        .filter(|value| *value > 0)
    else {
        return false;
    };
    let tank = state
        .group
        .members
        .iter()
        .filter(|m| {
            m.online
                && Some(m.entity) != player
                && m.role.as_deref() == Some("tank")
                && state.entities.0.get(&m.entity).is_some_and(|e| {
                    e.kind == EntityKind::Player
                        && e.health.is_some_and(|(hp, _)| hp > 0)
                        && e.position
                            .is_some_and(|p| p.map == player_position.map && p.point.is_finite())
                })
        })
        .filter_map(|m| table.entries_x100.get(&m.entity).copied())
        .max();
    tank.is_some_and(|tank| tank > 0 && u64::from(own) * 100 >= u64::from(tank) * 80)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_state::{AuthoritativeState, entities::EntityState, group::GroupMember};

    #[test]
    fn observed_group_threat_uses_only_fresh_server_amounts_and_assigned_living_tank() {
        use wow_state::group::{GroupLootMethod, ObservedGroupRoster, ObservedThreatTable};
        let (player, tank, enemy) = (EntityId(1), EntityId(2), EntityId(9));
        let mut state = AuthoritativeState::default();
        state.session.character_guid = Some(player.0);
        state.position.player = Some(Default::default());
        state.group.update_roster(ObservedGroupRoster {
            group: EntityId(41),
            counter: 1,
            raid: false,
            leader: tank,
            members: vec![GroupMember {
                entity: tank,
                online: true,
                role: Some("tank".into()),
                ..Default::default()
            }],
            loot_method: GroupLootMethod::NeedBeforeGreed,
        });
        for (id, kind, target) in [
            (tank, EntityKind::Player, Some(enemy)),
            (enemy, EntityKind::Unit, Some(tank)),
        ] {
            state.entities.0.insert(
                id,
                EntityState {
                    id,
                    kind,
                    hostile: id == enemy,
                    target,
                    position: Some(Default::default()),
                    unit_flags: Some(0x0008_0000),
                    health: Some((10, 10)),
                    ..Default::default()
                },
            );
        }
        state.group.observed_threat.insert(
            enemy,
            ObservedThreatTable {
                observed_at_ms: 1000,
                entries_x100: [(player, 7900), (tank, 10000)].into_iter().collect(),
            },
        );
        let held = |s: &AuthoritativeState, now| {
            holds_for_observed_threat(&Snapshot::from_state(s), GroupRole::Ranged, enemy, now)
        };
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(from_observed(&snapshot).preferred_target, Some(enemy));
        assert!(!held(&state, 1000));
        *state
            .group
            .observed_threat
            .get_mut(&enemy)
            .unwrap()
            .entries_x100
            .get_mut(&player)
            .unwrap() = 8000;
        assert!(held(&state, 1000));
        assert!(!held(&state, 3501));
        state.group.members[0].online = false;
        assert!(!held(&state, 1000));
        assert_eq!(
            from_observed(&Snapshot::from_state(&state)).preferred_target,
            None
        );
    }

    fn encounter(
        role: GroupRole,
        target_victim: Option<EntityId>,
        in_combat: Option<bool>,
        threat_delay_elapsed: bool,
    ) -> PullDecision {
        let target = EntityId(9);
        let member = EntityId(2);
        let mut state = AuthoritativeState::default();
        state.group.encounter_target = Some(target);
        state.group.members.push(GroupMember {
            entity: member,
            online: true,
            ..Default::default()
        });
        state.entities.0.insert(
            target,
            EntityState {
                id: target,
                hostile: true,
                target: target_victim,
                unit_flags: in_combat.map(|active| if active { 0x0008_0000 } else { 0 }),
                ..Default::default()
            },
        );
        pull_decision(
            &Snapshot::from_state(&state),
            role,
            Some(EntityId(1)),
            target,
            threat_delay_elapsed,
        )
    }

    #[test]
    fn tank_can_initiate_only_the_observed_group_encounter_target() {
        assert_eq!(
            encounter(GroupRole::Tank, None, Some(false), false),
            PullDecision::Engage
        );
    }

    #[test]
    fn non_tank_waits_until_target_is_in_combat_against_observed_member() {
        assert_eq!(
            encounter(GroupRole::Ranged, None, Some(false), false),
            PullDecision::WaitForGroupEngagement
        );
        assert_eq!(
            encounter(GroupRole::Ranged, Some(EntityId(2)), Some(true), false),
            PullDecision::WaitForThreatDelay
        );
        assert_eq!(
            encounter(GroupRole::Ranged, Some(EntityId(2)), Some(true), true),
            PullDecision::Engage
        );
    }

    #[test]
    fn non_tank_does_not_infer_authority_from_combat_flag_alone() {
        assert_eq!(
            encounter(GroupRole::Healer, Some(EntityId(88)), Some(true), true),
            PullDecision::WaitForGroupEngagement
        );
        assert_eq!(
            encounter(GroupRole::Healer, Some(EntityId(2)), None, true),
            PullDecision::WaitForGroupEngagement
        );
    }

    #[test]
    fn non_tank_cannot_assist_a_target_outside_the_observed_encounter() {
        let target = EntityId(8);
        let mut state = AuthoritativeState::default();
        state.group.encounter_target = Some(EntityId(9));
        state.entities.0.insert(
            target,
            EntityState {
                id: target,
                hostile: true,
                target: Some(EntityId(2)),
                unit_flags: Some(0x0008_0000),
                ..Default::default()
            },
        );
        assert_eq!(
            pull_decision(
                &Snapshot::from_state(&state),
                GroupRole::Melee,
                Some(EntityId(1)),
                target,
                true,
            ),
            PullDecision::WaitForGroupEngagement
        );
    }
}
