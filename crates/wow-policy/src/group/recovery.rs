//! Voluntary formation/pull recovery gates from current observed resources.
use wow_domain::{EntityId, GroupRole};
use wow_state::{
    Snapshot,
    entities::{EntityKind, EntityState},
};

const PLAYER_HEALTH_THRESHOLD: u64 = 70;
const HEALER_MANA_THRESHOLD: u64 = 30;
const MAX_HEALER_DISTANCE_YARDS: f32 = 60.;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GroupRecoveryHold {
    LowPlayerHealth,
    LowHealerMana(EntityId),
}

fn resource_below(resource: Option<(u32, u32)>, percent: u64) -> bool {
    resource.is_some_and(|(current, maximum)| {
        maximum > 0 && current <= maximum && u64::from(current) * 100 < u64::from(maximum) * percent
    })
}

/// Recovery evidence only; the caller must first ensure ordinary voluntary
/// work, rather than interrupting actual nearby combat or survival movement.
/// No unknown resource, stale roster, remote member, or non-mana pool creates a hold.
pub fn recovery_hold(snapshot: &Snapshot, effective_role: GroupRole) -> Option<GroupRecoveryHold> {
    let state = &snapshot.state;
    let player = state
        .session
        .character_guid
        .filter(|id| *id != 0)
        .map(EntityId)?;
    let position = state.position.player?;
    if !super::state::has_authoritative_roster(snapshot) || !position.point.is_finite() {
        return None;
    }
    let own = state.entities.0.get(&player)?;
    if own.kind != EntityKind::Player
        || !own
            .health
            .is_some_and(|(current, max)| current > 0 && current <= max)
    {
        return None;
    }
    if resource_below(own.health, PLAYER_HEALTH_THRESHOLD) {
        return Some(GroupRecoveryHold::LowPlayerHealth);
    }
    let low_mana = |member: &EntityState| {
        member.power_type == Some(0) && resource_below(member.power, HEALER_MANA_THRESHOLD)
    };
    if effective_role == GroupRole::Healer && low_mana(own) {
        return Some(GroupRecoveryHold::LowHealerMana(player));
    }
    state
        .group
        .members
        .iter()
        .filter(|member| {
            member
                .role
                .as_deref()
                .is_some_and(super::roles::role_is_healer)
                && super::state::visible_living_peer(snapshot, member, player, position)
                    .is_some_and(|(entity, _, distance)| {
                        distance <= MAX_HEALER_DISTANCE_YARDS && low_mana(entity)
                    })
        })
        .map(|member| member.entity)
        .min()
        .map(GroupRecoveryHold::LowHealerMana)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::{Vec3, WorldPosition};
    use wow_state::{
        AuthoritativeState,
        entities::EntityState,
        group::{GroupLifecycle, GroupMember},
    };

    fn fixture() -> AuthoritativeState {
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        let position = WorldPosition {
            map: 1,
            point: Vec3::default(),
            orientation: 0.,
        };
        state.position.player = Some(position);
        state.group.roster_identity = Some((EntityId(77), 1));
        state.group.lifecycle = GroupLifecycle::Active;
        state.group.members.push(GroupMember {
            entity: EntityId(2),
            role: Some("healer".into()),
            online: true,
            ..Default::default()
        });
        for id in [EntityId(1), EntityId(2)] {
            state.entities.0.insert(
                id,
                EntityState {
                    id,
                    kind: EntityKind::Player,
                    position: Some(position),
                    health: Some((100, 100)),
                    power: Some((29, 100)),
                    power_type: Some(0),
                    ..Default::default()
                },
            );
        }
        state
    }

    #[test]
    fn low_player_health_has_priority_over_observed_nearby_healer_mana() {
        let mut state = fixture();
        let hold = |state: &AuthoritativeState| {
            recovery_hold(&Snapshot::from_state(state), GroupRole::Melee)
        };
        assert_eq!(
            hold(&state),
            Some(GroupRecoveryHold::LowHealerMana(EntityId(2)))
        );
        state.entities.0.get_mut(&EntityId(1)).unwrap().health = Some((69, 100));
        assert_eq!(hold(&state), Some(GroupRecoveryHold::LowPlayerHealth));
        state.entities.0.get_mut(&EntityId(1)).unwrap().health = Some((0, 100));
        assert_eq!(hold(&state), None);
    }

    #[test]
    fn unknown_or_remote_healer_resource_never_stops_group() {
        let mut state = fixture();
        let hold = |state: &AuthoritativeState| {
            recovery_hold(&Snapshot::from_state(state), GroupRole::Tank)
        };
        state.entities.0.get_mut(&EntityId(2)).unwrap().power_type = None;
        assert_eq!(hold(&state), None);
        state.entities.0.get_mut(&EntityId(2)).unwrap().power_type = Some(0);
        state.entities.0.get_mut(&EntityId(2)).unwrap().power = Some((29, 0));
        assert_eq!(hold(&state), None);
        state.entities.0.get_mut(&EntityId(2)).unwrap().power = Some((29, 100));
        state
            .entities
            .0
            .get_mut(&EntityId(2))
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = 61.;
        assert_eq!(hold(&state), None);
        state
            .entities
            .0
            .get_mut(&EntityId(2))
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = 0.;
        state.group.roster_identity = None;
        assert_eq!(hold(&state), None);
    }

    #[test]
    fn explicit_local_healer_can_hold_without_self_roster_role() {
        let state = fixture();
        assert_eq!(
            recovery_hold(&Snapshot::from_state(&state), GroupRole::Healer),
            Some(GroupRecoveryHold::LowHealerMana(EntityId(1)))
        );
    }
}
