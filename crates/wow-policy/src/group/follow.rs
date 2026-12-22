use wow_domain::{EntityId, GroupRole, Vec3, WorldPosition, distance::Yards};
use wow_state::Snapshot;

pub const GROUP_FOLLOW_STOP_DISTANCE: f32 = 5.0;

/// Use the previous role-specific follow gaps in the new group policy.
pub fn role_stop_distance(role: GroupRole) -> f32 {
    match role {
        GroupRole::Tank => 4.0,
        GroupRole::Melee => 5.0,
        GroupRole::Healer => 20.0,
        GroupRole::Ranged | GroupRole::Support | GroupRole::Auto => 17.0,
    }
}

/// Follow an eligible observed leader, or the nearest eligible peer with
/// a stable tie break. A roster entry alone is not a movement anchor.
pub fn target_position(state: &Snapshot, player: EntityId) -> Option<WorldPosition> {
    let group = &state.state.group;
    let from = state.state.position.player?;
    if group.encounter_target.is_some() {
        return None;
    }
    super::state::online_members_except(state, Some(player))
        .filter_map(|id| {
            let member = state.state.entities.0.get(&id)?;
            let position = member.position?;
            if member.is_dead() || member.hostile {
                return None;
            }
            let distance = Yards::between_world(from, position)?;
            Some((id, distance.0, position))
        })
        .min_by(|(a, a_distance, _), (b, b_distance, _)| {
            (Some(*a) != group.leader)
                .cmp(&(Some(*b) != group.leader))
                .then_with(|| a_distance.total_cmp(b_distance))
                .then_with(|| a.cmp(b))
        })
        .map(|(_, _, position)| position)
}

/// Calculate a point on the line to the member, keeping the requested gap.
pub fn follow_destination(from: WorldPosition, target: WorldPosition, stop: f32) -> Option<Vec3> {
    if from.map != target.map
        || !from.point.is_finite()
        || !target.point.is_finite()
        || !stop.is_finite()
    {
        return None;
    }
    let dx = target.point.x - from.point.x;
    let dy = target.point.y - from.point.y;
    let dz = target.point.z - from.point.z;
    let distance = dx.hypot(dy).hypot(dz);
    if !distance.is_finite() || distance <= stop.max(0.0) || distance == 0.0 {
        return None;
    }
    let gap = stop.max(0.0).min(distance);
    Some(Vec3::new(
        target.point.x - dx / distance * gap,
        target.point.y - dy / distance * gap,
        target.point.z - dz / distance * gap,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_state::{AuthoritativeState, entities::EntityKind, group::GroupMember};

    fn position(map: u32, x: f32, y: f32) -> WorldPosition {
        WorldPosition {
            map,
            point: Vec3::new(x, y, 0.0),
            orientation: 0.0,
        }
    }

    #[test]
    fn destination_tracks_moving_member_and_keeps_stop_distance() {
        let first = follow_destination(position(1, 0.0, 0.0), position(1, 20.0, 0.0), 5.0).unwrap();
        let moved = follow_destination(position(1, 0.0, 0.0), position(1, 0.0, 20.0), 5.0).unwrap();
        assert_eq!(first, Vec3::new(15.0, 0.0, 0.0));
        assert_eq!(moved, Vec3::new(0.0, 15.0, 0.0));
    }

    #[test]
    fn target_position_requires_online_observed_member_state() {
        let mut state = AuthoritativeState::default();
        state.position.player = Some(position(1, 0.0, 0.0));
        state.group.members.push(GroupMember {
            entity: EntityId(2),
            online: true,
            ..Default::default()
        });
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(target_position(&snapshot, EntityId(1)), None);
        state.entities.0.insert(
            EntityId(2),
            wow_state::entities::EntityState {
                id: EntityId(2),
                kind: EntityKind::Player,
                position: Some(position(1, 8.0, 0.0)),
                ..Default::default()
            },
        );
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(
            target_position(&snapshot, EntityId(1)),
            Some(position(1, 8.0, 0.0))
        );
    }

    #[test]
    fn cross_map_leader_does_not_hide_same_map_member() {
        let mut state = AuthoritativeState::default();
        state.position.player = Some(position(1, 0.0, 0.0));
        state.group.leader = Some(EntityId(2));
        for (id, member_position) in [
            (EntityId(2), position(2, 50.0, 0.0)),
            (EntityId(3), position(1, 25.0, 0.0)),
        ] {
            state.group.members.push(GroupMember {
                entity: id,
                online: true,
                ..Default::default()
            });
            state.entities.0.insert(
                id,
                wow_state::entities::EntityState {
                    id,
                    kind: EntityKind::Player,
                    position: Some(member_position),
                    ..Default::default()
                },
            );
        }
        assert_eq!(
            target_position(&Snapshot::from_state(&state), EntityId(1)),
            Some(position(1, 25.0, 0.0))
        );
        state.position.player = None;
        assert_eq!(
            target_position(&Snapshot::from_state(&state), EntityId(1)),
            None
        );
    }

    fn observed_group_with_anchors() -> AuthoritativeState {
        use wow_state::entities::EntityState;

        let mut state = AuthoritativeState::default();
        state.position.player = Some(position(1, 0.0, 0.0));
        state.group.leader = Some(EntityId(2));
        for (id, member_position, health, hostile, online) in [
            (2, position(1, 30.0, 0.0), 100, false, true),
            (
                3,
                WorldPosition {
                    point: Vec3::new(1.0, 0.0, 25.0),
                    ..position(1, 1.0, 0.0)
                },
                100,
                false,
                true,
            ),
            (5, position(1, -9.0, 0.0), 100, false, true),
            (4, position(1, 9.0, 0.0), 100, false, true),
            (6, position(1, 2.0, 0.0), 100, true, true),
            (7, position(1, 3.0, 0.0), 100, false, false),
            (8, position(1, 4.0, 0.0), 0, false, true),
        ] {
            let id = EntityId(id);
            state.group.members.push(GroupMember {
                entity: id,
                online,
                ..Default::default()
            });
            state.entities.0.insert(
                id,
                EntityState {
                    id,
                    kind: EntityKind::Player,
                    position: Some(member_position),
                    health: Some((health, 100)),
                    hostile,
                    ..Default::default()
                },
            );
        }
        state
    }

    #[test]
    fn restores_follow_anchor_with_stable_nearest_peer_when_leader_is_ineligible() {
        let mut state = observed_group_with_anchors();
        let follow =
            |state: &AuthoritativeState| target_position(&Snapshot::from_state(state), EntityId(1));
        assert_eq!(follow(&state), Some(position(1, 30.0, 0.0)));
        state.entities.0.get_mut(&EntityId(2)).unwrap().mark_dead();
        assert_eq!(follow(&state), Some(position(1, 9.0, 0.0)));
        state.group.members.reverse();
        assert_eq!(follow(&state), Some(position(1, 9.0, 0.0)));
    }

    #[test]
    fn follow_anchor_ignores_leader_without_valid_same_map_geometry() {
        let mut state = observed_group_with_anchors();
        for leader_position in [
            Some(position(2, 0.0, 0.0)),
            Some(position(1, f32::NAN, 0.0)),
            None,
        ] {
            state.entities.0.get_mut(&EntityId(2)).unwrap().position = leader_position;
            assert_eq!(
                target_position(&Snapshot::from_state(&state), EntityId(1)),
                Some(position(1, 9.0, 0.0))
            );
        }
    }

    #[test]
    fn restores_follow_anchor_without_offline_hostile_or_confirmed_dead_candidates() {
        let mut state = observed_group_with_anchors();
        state.group.members.retain(|member| member.entity.0 >= 6);
        assert_eq!(
            target_position(&Snapshot::from_state(&state), EntityId(1)),
            None,
        );
    }

    #[test]
    fn follow_does_not_cross_map_or_move_inside_stop_distance() {
        assert_eq!(
            follow_destination(position(1, 0.0, 0.0), position(2, 20.0, 0.0), 5.0),
            None
        );
        assert_eq!(
            follow_destination(position(1, 0.0, 0.0), position(1, 4.0, 0.0), 5.0),
            None
        );
    }

    #[test]
    fn configured_roles_use_the_old_stop_distances() {
        assert_eq!(role_stop_distance(GroupRole::Tank), 4.0);
        assert_eq!(role_stop_distance(GroupRole::Melee), 5.0);
        assert_eq!(role_stop_distance(GroupRole::Healer), 20.0);
        assert_eq!(role_stop_distance(GroupRole::Ranged), 17.0);
        assert_eq!(role_stop_distance(GroupRole::Support), 17.0);
        assert_eq!(role_stop_distance(GroupRole::Auto), 17.0);
    }

    #[test]
    fn follow_gap_uses_three_dimensional_distance() {
        let from = position(1, 0.0, 0.0);
        let target = WorldPosition {
            point: Vec3::new(0.0, 0.0, 30.0),
            ..position(1, 0.0, 0.0)
        };
        let destination = follow_destination(from, target, 20.0).unwrap();
        assert_eq!(destination, Vec3::new(0.0, 0.0, 10.0));
    }

    #[test]
    fn encounter_target_preempts_follow() {
        let mut state = AuthoritativeState::default();
        state.position.player = Some(position(1, 0.0, 0.0));
        state.group.members.push(GroupMember {
            entity: EntityId(2),
            online: true,
            ..Default::default()
        });
        state.entities.0.insert(
            EntityId(2),
            wow_state::entities::EntityState {
                id: EntityId(2),
                position: Some(position(1, 20.0, 0.0)),
                ..Default::default()
            },
        );
        state.group.encounter_target = Some(EntityId(3));
        assert_eq!(
            target_position(&Snapshot::from_state(&state), EntityId(1)),
            None
        );
    }
}
