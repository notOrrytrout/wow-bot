use wow_domain::{EntityId, WorldPosition};
use wow_state::transport::TransportState;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportPhase {
    ApproachBoardingPoint,
    AwaitBoarding,
    Riding,
    Exit,
    Complete,
    Blocked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportAction {
    MoveToBoardingPoint,
    WaitForBoarding,
    WaitForRide,
    MoveToExitPoint,
    Complete,
    Blocked,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TransportTraversal {
    pub transport: EntityId,
    /// Caller-supplied grounded point already accepted by normal navigation.
    pub boarding_point: WorldPosition,
    /// Caller-supplied grounded point already accepted by normal navigation.
    pub exit_point: WorldPosition,
    pub proximity: f32,
    pub max_vertical_delta: f32,
    pub max_observations: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransportProgress {
    pub phase: TransportPhase,
    pub observations: u16,
}

impl Default for TransportProgress {
    fn default() -> Self {
        Self {
            phase: TransportPhase::ApproachBoardingPoint,
            observations: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransportStep {
    pub progress: TransportProgress,
    pub action: TransportAction,
}

/// Advance one bounded step using only authoritative passenger attachment and
/// caller-supplied, grounded waypoints. This helper never creates a waypoint.
pub fn advance_transport(
    traversal: TransportTraversal,
    mut progress: TransportProgress,
    current: Option<WorldPosition>,
    observed: &TransportState,
) -> TransportStep {
    if progress.phase == TransportPhase::Complete {
        return step(progress, TransportAction::Complete);
    }
    if progress.phase == TransportPhase::Blocked {
        return step(progress, TransportAction::Blocked);
    }
    if traversal.max_observations == 0 || progress.observations >= traversal.max_observations {
        progress.phase = TransportPhase::Blocked;
        return step(progress, TransportAction::Blocked);
    }
    progress.observations = progress.observations.saturating_add(1);

    // Never plan ground steps from a passenger attached to another platform.
    // A matching authoritative attachment can resume an interrupted traversal
    // without re-approaching the boarding point on the wrong floor.
    if observed.attached == Some(true) {
        if traversal.transport != EntityId(0)
            && observed
                .transport
                .is_some_and(|id| id != traversal.transport)
        {
            progress.phase = TransportPhase::Blocked;
            return step(progress, TransportAction::Blocked);
        }
        if observed.has_authoritative_attachment(traversal.transport) {
            progress.phase = TransportPhase::Riding;
            return step(progress, TransportAction::WaitForRide);
        }
        return step(
            progress,
            if progress.phase == TransportPhase::Riding || progress.phase == TransportPhase::Exit {
                TransportAction::WaitForRide
            } else {
                TransportAction::WaitForBoarding
            },
        );
    }

    match progress.phase {
        TransportPhase::ApproachBoardingPoint | TransportPhase::AwaitBoarding => {
            let Some(position) = same_map_position(current, traversal.boarding_point) else {
                progress.phase = TransportPhase::Blocked;
                return step(progress, TransportAction::Blocked);
            };
            let xy = (position.point.x - traversal.boarding_point.point.x)
                .hypot(position.point.y - traversal.boarding_point.point.y);
            // Distant dry-land travel uses the normal grounded route. The
            // strict local floor check only gates interaction with the dock.
            if !traversal.proximity.is_finite()
                || traversal.proximity < 0.
                || !traversal.max_vertical_delta.is_finite()
                || traversal.max_vertical_delta < 0.
                || (xy <= traversal.proximity
                    && !safe_local_waypoint(
                        current,
                        traversal.boarding_point,
                        traversal.max_vertical_delta,
                    ))
            {
                progress.phase = TransportPhase::Blocked;
                return step(progress, TransportAction::Blocked);
            }
            if near(current, traversal.boarding_point, traversal.proximity) {
                progress.phase = TransportPhase::AwaitBoarding;
                step(progress, TransportAction::WaitForBoarding)
            } else {
                progress.phase = TransportPhase::ApproachBoardingPoint;
                step(progress, TransportAction::MoveToBoardingPoint)
            }
        }
        TransportPhase::Riding => {
            if observed.attached == Some(false) {
                if !safe_local_waypoint(current, traversal.exit_point, traversal.max_vertical_delta)
                {
                    progress.phase = TransportPhase::Blocked;
                    return step(progress, TransportAction::Blocked);
                }
                if near(current, traversal.exit_point, traversal.proximity) {
                    progress.phase = TransportPhase::Complete;
                    step(progress, TransportAction::Complete)
                } else {
                    progress.phase = TransportPhase::Exit;
                    step(progress, TransportAction::MoveToExitPoint)
                }
            } else {
                step(progress, TransportAction::WaitForRide)
            }
        }
        TransportPhase::Exit => {
            if observed.attached != Some(false) {
                return step(progress, TransportAction::WaitForRide);
            }
            if !safe_local_waypoint(current, traversal.exit_point, traversal.max_vertical_delta) {
                progress.phase = TransportPhase::Blocked;
                return step(progress, TransportAction::Blocked);
            }
            if near(current, traversal.exit_point, traversal.proximity) {
                progress.phase = TransportPhase::Complete;
                step(progress, TransportAction::Complete)
            } else {
                step(progress, TransportAction::MoveToExitPoint)
            }
        }
        TransportPhase::Complete => step(progress, TransportAction::Complete),
        TransportPhase::Blocked => step(progress, TransportAction::Blocked),
    }
}

fn same_map_position(
    current: Option<WorldPosition>,
    waypoint: WorldPosition,
) -> Option<WorldPosition> {
    current.filter(|position| {
        position.point.is_finite() && waypoint.point.is_finite() && position.map == waypoint.map
    })
}

fn safe_local_waypoint(
    current: Option<WorldPosition>,
    waypoint: WorldPosition,
    max_vertical_delta: f32,
) -> bool {
    same_map_position(current, waypoint).is_some_and(|position| {
        max_vertical_delta.is_finite()
            && max_vertical_delta >= 0.0
            && (position.point.z - waypoint.point.z).abs() <= max_vertical_delta
    })
}

fn near(current: Option<WorldPosition>, waypoint: WorldPosition, radius: f32) -> bool {
    current.is_some_and(|position| {
        radius.is_finite() && radius >= 0.0 && position.point.distance(waypoint.point) <= radius
    })
}

fn step(progress: TransportProgress, action: TransportAction) -> TransportStep {
    TransportStep { progress, action }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::Vec3;

    fn pos(x: f32, z: f32) -> WorldPosition {
        WorldPosition {
            map: 1,
            point: Vec3::new(x, 0.0, z),
            orientation: 0.0,
        }
    }

    fn traversal(max_observations: u16) -> TransportTraversal {
        TransportTraversal {
            transport: EntityId(7),
            boarding_point: pos(0.0, 0.0),
            exit_point: pos(10.0, 0.0),
            proximity: 1.0,
            max_vertical_delta: 2.0,
            max_observations,
        }
    }

    #[test]
    fn waits_for_authoritative_boarding_and_exit() {
        let spec = traversal(8);
        let first = advance_transport(
            spec,
            TransportProgress::default(),
            Some(pos(3.0, 0.0)),
            &TransportState::default(),
        );
        assert_eq!(first.action, TransportAction::MoveToBoardingPoint);

        let board = advance_transport(
            spec,
            first.progress,
            Some(pos(0.0, 0.0)),
            &TransportState::default(),
        );
        assert_eq!(board.action, TransportAction::WaitForBoarding);

        let on_transport = TransportState {
            attached: Some(true),
            transport: Some(EntityId(7)),
            relative_position: Some(Vec3::default()),
            relative_orientation: Some(0.0),
            transport_time: Some(5),
        };
        let ride = advance_transport(spec, board.progress, Some(pos(0.0, 0.0)), &on_transport);
        assert_eq!(ride.action, TransportAction::WaitForRide);

        let off_transport = TransportState {
            attached: Some(false),
            ..Default::default()
        };
        let exit = advance_transport(spec, ride.progress, Some(pos(0.0, 0.0)), &off_transport);
        assert_eq!(exit.action, TransportAction::MoveToExitPoint);
        let done = advance_transport(spec, exit.progress, Some(pos(10.0, 0.0)), &off_transport);
        assert_eq!(done.action, TransportAction::Complete);
    }

    #[test]
    fn boarding_wait_recovers_from_dock_displacement_without_attachment() {
        let mut spec = traversal(8);
        spec.transport = EntityId(0);
        let waiting = advance_transport(
            spec,
            TransportProgress::default(),
            Some(spec.boarding_point),
            &TransportState::default(),
        );
        assert_eq!(waiting.action, TransportAction::WaitForBoarding);
        let displaced = advance_transport(
            spec,
            waiting.progress,
            Some(pos(14., 2.)),
            &TransportState::default(),
        );
        assert_eq!(displaced.action, TransportAction::MoveToBoardingPoint);
        let wrong_floor = advance_transport(
            spec,
            waiting.progress,
            Some(pos(0., 20.)),
            &TransportState::default(),
        );
        assert_eq!(wrong_floor.action, TransportAction::Blocked);
    }

    #[test]
    fn distant_ground_approach_may_start_at_a_different_elevation() {
        let spec = traversal(8);
        let approach = advance_transport(
            spec,
            TransportProgress::default(),
            Some(pos(40., 12.)),
            &TransportState::default(),
        );
        assert_eq!(approach.action, TransportAction::MoveToBoardingPoint);
        let wrong_floor_at_dock = advance_transport(
            spec,
            approach.progress,
            Some(pos(0., 12.)),
            &TransportState::default(),
        );
        assert_eq!(wrong_floor_at_dock.action, TransportAction::Blocked);
    }

    #[test]
    fn rejects_cross_floor_waypoints_and_missing_relative_attachment() {
        let mut spec = traversal(3);
        spec.boarding_point = pos(0.0, 20.0);
        let blocked = advance_transport(
            spec,
            TransportProgress::default(),
            Some(pos(0.0, 0.0)),
            &TransportState::default(),
        );
        assert_eq!(blocked.action, TransportAction::Blocked);

        let mut spec = traversal(3);
        let no_relative_pose = TransportState {
            attached: Some(true),
            transport: Some(EntityId(7)),
            ..Default::default()
        };
        let waiting = advance_transport(
            spec,
            TransportProgress {
                phase: TransportPhase::AwaitBoarding,
                observations: 0,
            },
            Some(pos(0.0, 0.0)),
            &no_relative_pose,
        );
        assert_eq!(waiting.action, TransportAction::WaitForBoarding);
        spec.max_observations = 1;
        let blocked = advance_transport(
            spec,
            waiting.progress,
            Some(pos(0.0, 0.0)),
            &no_relative_pose,
        );
        assert_eq!(blocked.action, TransportAction::Blocked);
    }

    #[test]
    fn recovers_an_already_attached_elevator_passenger_and_waits_for_exit_floor() {
        let mut spec = traversal(8);
        spec.exit_point = pos(10., 20.);
        let riding = TransportState {
            attached: Some(true),
            transport: Some(spec.transport),
            relative_position: Some(Vec3::default()),
            relative_orientation: Some(0.),
            transport_time: Some(1),
        };
        let first = advance_transport(
            spec,
            TransportProgress::default(),
            Some(pos(0., 10.)),
            &riding,
        );
        assert_eq!(first.action, TransportAction::WaitForRide);
        assert_eq!(first.progress.phase, TransportPhase::Riding);
        let flicker = advance_transport(
            spec,
            first.progress,
            Some(pos(0., 15.)),
            &TransportState::default(),
        );
        assert_eq!(flicker.action, TransportAction::WaitForRide);
        let detached = TransportState {
            attached: Some(false),
            ..Default::default()
        };
        let exit = advance_transport(spec, flicker.progress, Some(pos(8., 20.)), &detached);
        assert_eq!(exit.action, TransportAction::MoveToExitPoint);
        let done = advance_transport(spec, exit.progress, Some(pos(10., 20.)), &detached);
        assert_eq!(done.action, TransportAction::Complete);
    }

    #[test]
    fn will_not_complete_or_walk_an_elevator_exit_from_another_transport() {
        let mut spec = traversal(6);
        spec.exit_point = pos(10., 20.);
        let exiting = TransportProgress {
            phase: TransportPhase::Exit,
            observations: 1,
        };
        let other = TransportState {
            attached: Some(true),
            transport: Some(EntityId(8)),
            relative_position: Some(Vec3::default()),
            relative_orientation: Some(0.),
            ..Default::default()
        };
        let rejected = advance_transport(spec, exiting, Some(spec.exit_point), &other);
        assert_eq!(rejected.action, TransportAction::Blocked);
        let same = TransportState {
            transport: Some(spec.transport),
            ..other
        };
        let resume = advance_transport(spec, exiting, Some(spec.exit_point), &same);
        assert_eq!(resume.action, TransportAction::WaitForRide);
        assert_eq!(resume.progress.phase, TransportPhase::Riding);
    }

    #[test]
    fn bounds_observation_retries() {
        let spec = traversal(1);
        let first = advance_transport(
            spec,
            TransportProgress::default(),
            Some(pos(3.0, 0.0)),
            &TransportState::default(),
        );
        let second = advance_transport(
            spec,
            first.progress,
            Some(pos(3.0, 0.0)),
            &TransportState::default(),
        );
        assert_eq!(second.action, TransportAction::Blocked);
    }
}
