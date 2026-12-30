use std::collections::BTreeSet;
use wow_domain::{EntityId, GameplayCommand};
use wow_state::{
    AuthoritativeState, Snapshot,
    entities::{EntityKind, FactionReaction},
};

// Stock Unit::_IsValidAttackTarget ordinary restrictions. Player-control
// bits additionally exclude NPC bodies from automatic PvE offense; they
// are not physical immunity, nor a new player-vs-player policy.
const NON_ATTACKABLE_PVE_FLAGS: u32 =
    0x0000_0002 | 0x0000_0080 | 0x0000_0100 | 0x0001_0000 | 0x0010_0000 | 0x0200_0000;
const PLAYER_CONTROLLED_UNIT_FLAGS: u32 = 0x0000_0008 | 0x0100_0000;

/// Positive, current NPC target disqualification. Missing flags/ownership
/// are not negative evidence. Keep raw attackers separate: an observed
/// source of pressure can remain dangerous without authorizing offense.
pub fn pve_target_explicitly_disqualified(state: &AuthoritativeState, target: EntityId) -> bool {
    let Some(entity) = state.entities.0.get(&target) else {
        return false;
    };
    if entity.kind != EntityKind::Unit {
        return false;
    }
    entity
        .unit_flags
        .is_some_and(|flags| flags & (NON_ATTACKABLE_PVE_FLAGS | PLAYER_CONTROLLED_UNIT_FLAGS) != 0)
        || entity.summoned_by.is_some_and(|owner| {
            owner.0 != 0
                && (state.session.character_guid == Some(owner.0)
                    || state.entities.0.get(&owner).is_some_and(|observed| {
                        observed.id == owner && observed.kind == EntityKind::Player
                    }))
        })
        || (state.pet.control_known && state.pet.guid == Some(target))
        || state.control.mover == Some(target)
}

/// Only ordinary known damaging spells (including equipped-wand Shoot).
/// Unclassified and beneficial spell behavior is unchanged.
pub fn known_offensive_spell(spell: u32) -> bool {
    spell == 5019 || super::spells::metadata(spell).is_some_and(|metadata| metadata.attack_spell)
}

pub fn pve_offensive_target_disqualified(
    state: &AuthoritativeState,
    command: &GameplayCommand,
) -> bool {
    let target = match command {
        GameplayCommand::Attack(target) | GameplayCommand::PetAttack { target, .. } => *target,
        GameplayCommand::Cast {
            spell,
            target: Some(target),
        } if known_offensive_spell(*spell) => *target,
        _ => return false,
    };
    pve_target_explicitly_disqualified(state, target)
}

/// Authoritative GUIDs whose attackers are part of the bot's active encounter.
/// Pressure recognition is separate from authorization to attack a player.
pub fn protected_guids(snapshot: &Snapshot) -> BTreeSet<EntityId> {
    let mut protected = BTreeSet::new();
    if let Some(player) = snapshot.state.session.character_guid.map(EntityId) {
        protected.insert(player);
        let entities = &snapshot.state.entities;
        // UNIT_FLAG_FLEEING. Do not start a rescue while fleeing.
        let fleeing = entities
            .0
            .get(&player)
            .and_then(|e| e.unit_flags)
            .is_some_and(|flags| flags & 0x0080_0000 != 0);
        if !fleeing {
            let pet = snapshot.state.pet.guid;
            if let Some(id) = pet
                && !entities.0.contains_key(&id)
                && snapshot.state.pet.control_known
            {
                protected.insert(id);
            }
            for (&id, entity) in &entities.0 {
                if (Some(id) == pet || entity.summoned_by == Some(player))
                    && entity.kind == EntityKind::Unit
                    && !entity.is_dead()
                    && is_on_active_map(snapshot, entity)
                {
                    protected.insert(id);
                }
            }
        }
    }
    if let Some(mover) = snapshot.state.control.mover {
        protected.insert(mover);
    }
    protected.extend(crate::group::state::online_members_except(snapshot, None));
    protected
}

pub fn is_attacking_player_or_group(snapshot: &Snapshot, entity: EntityId) -> bool {
    let Some(attacker) = snapshot.state.entities.0.get(&entity) else {
        return false;
    };
    is_on_active_map(snapshot, attacker)
        && is_attacking_protected_guid(attacker, &protected_guids(snapshot))
}

fn is_on_active_map(snapshot: &Snapshot, entity: &wow_state::entities::EntityState) -> bool {
    snapshot
        .state
        .control
        .active_position(snapshot.state.position.player)
        .zip(entity.position)
        .is_none_or(|(player, position)| player.map == position.map && position.point.is_finite())
}

fn is_attacking_protected_guid(
    attacker: &wow_state::entities::EntityState,
    protected: &BTreeSet<EntityId>,
) -> bool {
    attacker.kind == EntityKind::Unit
        && !attacker.is_dead()
        && attacker.faction_reaction != FactionReaction::Friendly
        // Explicit idle disagrees with targeting alone. If combat flags are
        // absent retain the legacy fallback unless we know the unit is neutral.
        && (attacker.in_combat() == Some(true)
            || attacker.in_combat().is_none()
                && attacker.faction_reaction != FactionReaction::Neutral)
        && attacker
            .target
            .is_some_and(|target| protected.contains(&target))
}

pub fn survival_attacker(snapshot: &Snapshot) -> Option<EntityId> {
    pressure_attackers(snapshot).into_iter().next()
}

/// Same local world and confirmed hostile PvP combat are sufficient for
/// defensive pressure, but do not authorize a player attack.
pub fn pvp_pressure_victim(snapshot: &Snapshot, enemy: EntityId) -> Option<EntityId> {
    let state = &snapshot.state;
    let player = state.session.character_guid.map(EntityId)?;
    let attacker = state.entities.0.get(&enemy)?;
    let (from, to) = state
        .control
        .active_position(state.position.player)
        .zip(attacker.position)?;
    if attacker.kind != EntityKind::Player
        || !attacker.hostile
        || attacker.is_dead()
        || attacker.in_combat() != Some(true)
        || attacker.faction_reaction == FactionReaction::Friendly
        || from.map != to.map
        || !from.point.is_finite()
        || !to.point.is_finite()
        || from.point.distance(to.point) > 40.
    {
        return None;
    }
    let protected = protected_guids(snapshot);
    let target = attacker.target.filter(|victim| protected.contains(victim));
    if target == Some(player) || target == state.control.mover && target.is_some() {
        return target;
    }
    // A previously observed directly targeting combatant contributes local
    // pressure while both remain in combat; this is not a damage receipt.
    if state.observed_pvp_pressure.contains(&enemy)
        && state.entities.0.get(&player).and_then(|e| e.in_combat()) == Some(true)
        && from.point.distance(to.point) <= 40.
    {
        return Some(player);
    }
    target.filter(|_| from.point.distance(to.point) <= 40.)
}

pub fn pressure_attackers(snapshot: &Snapshot) -> Vec<EntityId> {
    let state = &snapshot.state;
    let from = state.control.active_position(state.position.player);
    let player = state.session.character_guid.map(EntityId);
    let mut result = attackers(snapshot);
    result.retain(|id| {
        let Some(enemy) = state.entities.0.get(id) else {
            return false;
        };
        let direct = enemy.target == player
            || enemy.target == state.control.mover && state.control.mover.is_some();
        let group_only = enemy.target.is_some_and(|victim| {
            Some(victim) != state.pet.guid
                && state
                    .entities
                    .0
                    .get(&victim)
                    .is_none_or(|e| e.summoned_by != player)
        });
        direct
            || !group_only
            || from
                .zip(enemy.position)
                .is_none_or(|(a, b)| a.map == b.map && a.point.distance(b.point) <= 40.)
    });
    result.extend(
        state
            .entities
            .0
            .keys()
            .copied()
            .filter(|&id| pvp_pressure_victim(snapshot, id).is_some()),
    );
    result.sort_by(|a, b| {
        let key = |id: EntityId| {
            let entity = &state.entities.0[&id];
            let target = pvp_pressure_victim(snapshot, id).or(entity.target);
            (
                target != player,
                from.zip(entity.position)
                    .map_or(f32::INFINITY, |(p, q)| p.point.distance(q.point)),
            )
        };
        let (ad, ar) = key(*a);
        let (bd, br) = key(*b);
        ad.cmp(&bd)
            .then_with(|| ar.total_cmp(&br))
            .then_with(|| a.cmp(b))
    });
    result
}

pub fn attackers(snapshot: &Snapshot) -> Vec<EntityId> {
    let protected = protected_guids(snapshot);
    let player_position = snapshot
        .state
        .control
        .active_position(snapshot.state.position.player)
        .map(|p| p.point);
    let mut threats: Vec<_> = snapshot
        .state
        .entities
        .0
        .iter()
        .filter(|(_, attacker)| {
            is_on_active_map(snapshot, attacker)
                && is_attacking_protected_guid(attacker, &protected)
        })
        .collect();
    threats.sort_by(|(a_id, a), (b_id, b)| {
        let distance =
            |entity: &wow_state::entities::EntityState| match (player_position, entity.position) {
                (Some(player), Some(position)) => player.distance(position.point),
                _ => f32::INFINITY,
            };
        let player = snapshot.state.session.character_guid.map(EntityId);
        let direct = |unit: &wow_state::entities::EntityState| unit.target == player;
        direct(b)
            .cmp(&direct(a))
            .then_with(|| distance(a).total_cmp(&distance(b)))
            .then_with(|| a_id.cmp(b_id))
    });
    threats.into_iter().map(|(id, _)| *id).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_state::{AuthoritativeState, entities::EntityState, group::GroupMember};

    #[test]
    fn defend_owned_companions_unless_fleeing_and_switch_to_direct_threats() {
        let mut state = AuthoritativeState::default();
        state.session.character_guid = Some(1);
        state.pet.control_known = true;
        state.pet.guid = Some(EntityId(2));
        for (id, owner, target) in [
            (1, None, None),
            (2, None, None),
            (3, Some(1), None),
            (4, Some(8), None),
            (5, None, Some(2)),
        ] {
            state.entities.0.insert(
                EntityId(id),
                EntityState {
                    id: EntityId(id),
                    kind: EntityKind::Unit,
                    summoned_by: owner.map(EntityId),
                    target: target.map(EntityId),
                    ..Default::default()
                },
            );
        }
        let select = |state: &AuthoritativeState| survival_attacker(&Snapshot::from_state(state));
        assert_eq!(select(&state), Some(EntityId(5)));
        state.entities.0.get_mut(&EntityId(5)).unwrap().target = Some(EntityId(4));
        assert_eq!(select(&state), None);
        state.entities.0.get_mut(&EntityId(5)).unwrap().target = Some(EntityId(3));
        assert_eq!(select(&state), Some(EntityId(5)));
        state.entities.0.get_mut(&EntityId(1)).unwrap().unit_flags = Some(0x0080_0000);
        assert_eq!(select(&state), None);
        state.entities.0.get_mut(&EntityId(1)).unwrap().unit_flags = None;
        state.entities.0.insert(
            EntityId(9),
            EntityState {
                id: EntityId(9),
                kind: EntityKind::Unit,
                target: Some(EntityId(1)),
                ..Default::default()
            },
        );
        assert_eq!(select(&state), Some(EntityId(9)));
        state.entities.0.get_mut(&EntityId(9)).unwrap().mark_dead();
        state.entities.0.get_mut(&EntityId(3)).unwrap().mark_dead();
        assert_eq!(select(&state), None);
    }

    #[test]
    fn npc_targeting_player_is_survival_attacker_even_without_pull_ownership() {
        let mut state = AuthoritativeState::default();
        state.session.character_guid = Some(1);
        state.entities.0.insert(
            EntityId(9),
            EntityState {
                id: EntityId(9),
                kind: EntityKind::Unit,
                health: Some((10, 10)),
                target: Some(EntityId(1)),
                ..Default::default()
            },
        );
        assert_eq!(
            survival_attacker(&Snapshot::from_state(&state)),
            Some(EntityId(9))
        );
    }

    #[test]
    fn npc_targeting_online_group_member_is_engaged() {
        let mut state = AuthoritativeState::default();
        state.session.character_guid = Some(1);
        state.group.members.push(GroupMember {
            entity: EntityId(2),
            name: "ally".into(),
            role: None,
            online: true,
        });
        state.group.members.push(GroupMember {
            entity: EntityId(3),
            name: "offline ally".into(),
            role: None,
            online: false,
        });
        state.entities.0.insert(
            EntityId(9),
            EntityState {
                id: EntityId(9),
                kind: EntityKind::Unit,
                health: Some((10, 10)),
                target: Some(EntityId(2)),
                ..Default::default()
            },
        );
        let snapshot = Snapshot::from_state(&state);
        assert!(!protected_guids(&snapshot).contains(&EntityId(3)));
        assert!(is_attacking_player_or_group(&snapshot, EntityId(9)));
    }

    #[test]
    fn stale_cross_map_threat_does_not_preempt_live_attacker() {
        let mut state = AuthoritativeState::default();
        state.session.character_guid = Some(1);
        state.position.player = Some(wow_domain::WorldPosition::default());
        for (id, map, x) in [(EntityId(8), 1, 1.0), (EntityId(9), 0, 20.0)] {
            state.entities.0.insert(
                id,
                EntityState {
                    id,
                    kind: EntityKind::Unit,
                    target: Some(EntityId(1)),
                    position: Some(wow_domain::WorldPosition {
                        map,
                        point: wow_domain::Vec3::new(x, 0.0, 0.0),
                        orientation: 0.0,
                    }),
                    ..Default::default()
                },
            );
        }
        let snapshot = Snapshot::from_state(&state);
        assert!(!is_attacking_player_or_group(&snapshot, EntityId(8)));
        assert_eq!(survival_attacker(&snapshot), Some(EntityId(9)));
    }

    #[test]
    fn distant_group_pressure_does_not_count_as_local_direct_threat() {
        use wow_domain::{Vec3, WorldPosition};
        let mut state = AuthoritativeState::default();
        state.session.character_guid = Some(1);
        state.position.player = Some(WorldPosition::default());
        state.group.members.push(GroupMember {
            entity: EntityId(2),
            online: true,
            ..Default::default()
        });
        state.entities.0.insert(
            EntityId(9),
            EntityState {
                id: EntityId(9),
                kind: EntityKind::Unit,
                hostile: true,
                unit_flags: Some(0x0008_0000),
                target: Some(EntityId(2)),
                position: Some(WorldPosition {
                    point: Vec3::new(100., 0., 0.),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let snapshot = Snapshot::from_state(&state);
        assert!(pressure_attackers(&snapshot).is_empty());
        assert!(is_attacking_player_or_group(&snapshot, EntityId(9)));
        state
            .entities
            .0
            .get_mut(&EntityId(9))
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = 15.;
        assert_eq!(
            pressure_attackers(&Snapshot::from_state(&state)),
            vec![EntityId(9)]
        );
        state.entities.0.get_mut(&EntityId(9)).unwrap().target = Some(EntityId(1));
        state
            .entities
            .0
            .get_mut(&EntityId(9))
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = 100.;
        assert_eq!(
            pressure_attackers(&Snapshot::from_state(&state)),
            vec![EntityId(9)]
        );
    }

    #[test]
    fn hostile_combat_player_is_pressure_not_offense_authority_and_retarget_keeps_local_evidence() {
        use wow_domain::{Vec3, WorldPosition};
        let mut state = AuthoritativeState::default();
        state.session.character_guid = Some(1);
        state.session.in_world = true;
        state.position.player = Some(WorldPosition {
            map: 489,
            ..Default::default()
        });
        let owner = EntityState {
            id: EntityId(1),
            kind: EntityKind::Player,
            unit_flags: Some(0x0008_0000),
            health: Some((100, 100)),
            ..Default::default()
        };
        state.entities.0.insert(owner.id, owner);
        let mut enemy = EntityState {
            id: EntityId(9),
            kind: EntityKind::Player,
            hostile: true,
            health: Some((100, 100)),
            target: Some(EntityId(1)),
            unit_flags: Some(0x0008_0000),
            position: Some(WorldPosition {
                map: 489,
                point: Vec3::new(4., 0., 0.),
                orientation: 0.,
            }),
            ..Default::default()
        };
        wow_state::reduce(
            &mut state,
            wow_state::ProtocolObservation::EntityUpsert {
                entity: enemy.clone(),
            },
        );
        let snap = Snapshot::from_state(&state);
        assert_eq!(survival_attacker(&snap), Some(enemy.id));
        assert!(!is_attacking_player_or_group(&snap, enemy.id));
        assert!(attackers(&snap).is_empty());
        enemy.target = Some(EntityId(88));
        wow_state::reduce(
            &mut state,
            wow_state::ProtocolObservation::EntityUpsert {
                entity: enemy.clone(),
            },
        );
        let snap = Snapshot::from_state(&state);
        assert_eq!(pvp_pressure_victim(&snap, enemy.id), Some(EntityId(1)));
        enemy.target = None;
        wow_state::reduce(
            &mut state,
            wow_state::ProtocolObservation::EntityUpsert {
                entity: enemy.clone(),
            },
        );
        assert_eq!(
            survival_attacker(&Snapshot::from_state(&state)),
            Some(enemy.id)
        );
        enemy.unit_flags = Some(0);
        wow_state::reduce(
            &mut state,
            wow_state::ProtocolObservation::EntityUpsert {
                entity: enemy.clone(),
            },
        );
        assert_eq!(survival_attacker(&Snapshot::from_state(&state)), None);
        enemy.unit_flags = Some(0x0008_0000);
        enemy.target = Some(EntityId(1));
        enemy.hostile = false;
        wow_state::reduce(
            &mut state,
            wow_state::ProtocolObservation::EntityUpsert { entity: enemy },
        );
        assert_eq!(survival_attacker(&Snapshot::from_state(&state)), None);
    }

    #[test]
    fn player_merely_targeting_bot_is_not_auto_attacked() {
        let mut state = AuthoritativeState::default();
        state.session.character_guid = Some(1);
        state.entities.0.insert(
            EntityId(9),
            EntityState {
                id: EntityId(9),
                kind: EntityKind::Player,
                health: Some((10, 10)),
                target: Some(EntityId(1)),
                ..Default::default()
            },
        );
        assert_eq!(survival_attacker(&Snapshot::from_state(&state)), None);
    }
}
