use wow_domain::{EntityId, WorldPosition, distance::Yards};
use wow_state::{
    Snapshot,
    entities::{EntityKind, EntityState},
    group::{GroupLifecycle, GroupMember},
};

/// A current, explicitly observed active roster is required for coordinated work.
pub fn has_authoritative_roster(snapshot: &Snapshot) -> bool {
    let state = &snapshot.state;
    state.session.in_world
        && state.session.character_guid.is_some_and(|id| id != 0)
        && state.group.lifecycle == GroupLifecycle::Active
        && state.group.roster_identity.is_some_and(|(id, _)| id.0 != 0)
}

/// The exact visible player entity for a living, nonhostile online roster peer.
/// Callers establish authoritative roster context before consulting this helper.
pub(super) fn visible_living_peer<'a>(
    snapshot: &'a Snapshot,
    member: &GroupMember,
    player: EntityId,
    from: WorldPosition,
) -> Option<(&'a EntityState, WorldPosition, f32)> {
    if !member.online || member.entity.0 == 0 || member.entity == player {
        return None;
    }
    let entity = snapshot.state.entities.0.get(&member.entity)?;
    let position = entity.position?;
    if entity.kind != EntityKind::Player
        || entity.hostile
        || !entity
            .health
            .is_some_and(|(current, maximum)| current > 0 && current <= maximum)
    {
        return None;
    }
    let distance = Yards::between_world(from, position)?.0;
    Some((entity, position, distance))
}

/// Known living local tank other than self. Unknown, offline, dead or distant
/// roster entries cannot suppress a healer's ordinary policy.
pub fn has_living_nearby_tank(snapshot: &Snapshot, max_distance_yards: f32) -> bool {
    if !has_authoritative_roster(snapshot)
        || !max_distance_yards.is_finite()
        || max_distance_yards < 0.
    {
        return false;
    }
    let state = &snapshot.state;
    let Some((player, from)) = state
        .session
        .character_guid
        .map(EntityId)
        .zip(state.position.player)
    else {
        return false;
    };
    state.group.members.iter().any(|member| {
        member.role.as_deref().is_some_and(role_is_tank)
            && visible_living_peer(snapshot, member, player, from)
                .is_some_and(|(_, _, distance)| distance <= max_distance_yards)
    })
}

pub fn online_members_except(
    state: &Snapshot,
    excluded: Option<EntityId>,
) -> impl Iterator<Item = EntityId> + '_ {
    state
        .state
        .group
        .members
        .iter()
        .filter(move |member| member.online && Some(member.entity) != excluded)
        .map(|member| member.entity)
}

pub fn observed_member(state: &Snapshot, id: EntityId) -> bool {
    online_members_except(state, None).any(|member| member == id)
}
pub fn leader(state: &Snapshot) -> Option<EntityId> {
    state.state.group.leader
}

pub(super) fn normalized_role(role: &str) -> String {
    role.trim().to_ascii_lowercase().replace([' ', '-'], "_")
}

pub(super) fn tank_role_priority(role: &str) -> u8 {
    match normalized_role(role).as_str() {
        "main_tank" => 3,
        "tank" => 2,
        "off_tank" => 1,
        _ => 0,
    }
}

pub fn role_is_tank(role: &str) -> bool {
    tank_role_priority(role) > 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_state::{AuthoritativeState, group::GroupMember};

    #[test]
    fn recognizes_tank_role_labels_without_guessing_other_roles() {
        for tank in ["tank", " Main Tank ", "OFF-TANK", "off_tank"] {
            assert!(role_is_tank(tank));
        }
        for other in ["", "dps", "healer", "tank candidate"] {
            assert!(!role_is_tank(other));
        }
    }

    #[test]
    fn online_member_filter_excludes_the_player_and_offline_members() {
        let mut state = AuthoritativeState::default();
        state.group.members = vec![
            GroupMember {
                entity: EntityId(1),
                online: true,
                ..Default::default()
            },
            GroupMember {
                entity: EntityId(2),
                online: true,
                ..Default::default()
            },
            GroupMember {
                entity: EntityId(3),
                online: false,
                ..Default::default()
            },
        ];
        let snapshot = Snapshot::from_state(&state);

        assert_eq!(
            online_members_except(&snapshot, Some(EntityId(1))).collect::<Vec<_>>(),
            vec![EntityId(2)]
        );
        assert_eq!(
            online_members_except(&snapshot, None).collect::<Vec<_>>(),
            vec![EntityId(1), EntityId(2)]
        );
    }

    #[test]
    fn nearby_tank_requires_living_same_map_visible_authoritative_peer() {
        use wow_domain::Vec3;
        let mut state = AuthoritativeState::default();
        let position = WorldPosition {
            map: 1,
            point: Vec3::default(),
            orientation: 0.,
        };
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.position.player = Some(position);
        state.group.lifecycle = GroupLifecycle::Active;
        state.group.roster_identity = Some((EntityId(10), 1));
        state.group.members = vec![GroupMember {
            entity: EntityId(2),
            role: Some("main_tank".into()),
            online: true,
            ..Default::default()
        }];
        state.entities.0.insert(
            EntityId(2),
            EntityState {
                id: EntityId(2),
                kind: EntityKind::Player,
                health: Some((10, 10)),
                position: Some(position),
                ..Default::default()
            },
        );
        let check =
            |state: &AuthoritativeState| has_living_nearby_tank(&Snapshot::from_state(state), 40.);
        assert!(check(&state));
        state
            .entities
            .0
            .get_mut(&EntityId(2))
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = 41.;
        assert!(!check(&state));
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
        state.entities.0.get_mut(&EntityId(2)).unwrap().health = None;
        assert!(!check(&state));
        state.entities.0.get_mut(&EntityId(2)).unwrap().health = Some((10, 10));
        state.group.roster_identity = None;
        assert!(!check(&state));
    }
}
