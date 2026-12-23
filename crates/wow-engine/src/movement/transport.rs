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
    /// Take a caller-verified local step onto a stopped platform.
    BoardTransport,
    WaitForRide,
    /// Take a caller-verified local step off a stopped platform.
    DisembarkTransport,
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

/// A local transfer already verified against the selected platform and the
/// normal movement controller. The platform point is the observed contact
/// point at the stop, not a guessed world position or unverified route node.
/// Callers may supply this only for a stable, stopped platform with a safe,
/// authorized movement step between it and the authored ground stop.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VerifiedTransportTransfer {
    pub transport: EntityId,
    pub platform_position: WorldPosition,
    pub next_step: WorldPosition,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TransportEvidence {
    /// A new relevant server observation, not a repeated scheduler tick.
    pub fresh_observation: bool,
    /// Freshly verified boarding step; absent while position, safety or
    /// movement capability is unknown.
    pub boarding: Option<VerifiedTransportTransfer>,
    /// Freshly verified disembark step; requires a supported passenger step.
    pub exit: Option<VerifiedTransportTransfer>,
}

/// Conservative compatibility entry point: no transfer capability or new
/// observation is assumed. The caller separately enforces a wall-time bound.
pub fn advance_transport(
    traversal: TransportTraversal,
    progress: TransportProgress,
    current: Option<WorldPosition>,
    observed: &TransportState,
) -> TransportStep {
    advance_transport_with_evidence(
        traversal,
        progress,
        current,
        observed,
        TransportEvidence::default(),
    )
}

/// Advance one bounded step using authoritative attachment and caller-verified
/// stop evidence. This never fabricates attachment, a waypoint or arrival.
pub fn advance_transport_with_evidence(
    traversal: TransportTraversal,
    mut progress: TransportProgress,
    current: Option<WorldPosition>,
    observed: &TransportState,
    evidence: TransportEvidence,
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
    if evidence.fresh_observation {
        progress.observations = progress.observations.saturating_add(1);
    }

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
            // Do not claim detachment or advance the phase just because a step
            // was issued. Only a subsequent server observation can establish
            // that the passenger is no longer attached.
            let action = if evidence.fresh_observation
                && evidence.exit.is_some_and(|transfer| {
                    valid_local_transfer(traversal, current, traversal.exit_point, transfer)
                }) {
                TransportAction::DisembarkTransport
            } else {
                TransportAction::WaitForRide
            };
            return step(progress, action);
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
                // Unknown attachment is not the same as confirmed grounded.
                // A verified step may be retried only on fresh evidence.
                let action = if observed.attached == Some(false)
                    && evidence.fresh_observation
                    && evidence.boarding.is_some_and(|transfer| {
                        valid_local_transfer(traversal, current, traversal.boarding_point, transfer)
                    }) {
                    TransportAction::BoardTransport
                } else {
                    TransportAction::WaitForBoarding
                };
                step(progress, action)
            } else {
                progress.phase = TransportPhase::ApproachBoardingPoint;
                step(progress, TransportAction::MoveToBoardingPoint)
            }
        }
        TransportPhase::Riding | TransportPhase::Exit => {
            if observed.attached != Some(false) {
                return step(progress, TransportAction::WaitForRide);
            }
            // A detach on another part of the map (teleport, wrong stop, or
            // swimming) is not arrival at this leg's authored terminal.
            const EXIT_LOCAL_HORIZON: f32 = 25.0;
            if !safe_local_waypoint(current, traversal.exit_point, traversal.max_vertical_delta)
                || !near(current, traversal.exit_point, EXIT_LOCAL_HORIZON)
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
        }
        TransportPhase::Complete => step(progress, TransportAction::Complete),
        TransportPhase::Blocked => step(progress, TransportAction::Blocked),
    }
}

/// Verify the evidence is for this exact leg and a short local maneuver. The
/// geometry check is additional to, not a replacement for, the caller's
/// grounded path and stopped-platform checks.
fn valid_local_transfer(
    traversal: TransportTraversal,
    current: Option<WorldPosition>,
    stop: WorldPosition,
    transfer: VerifiedTransportTransfer,
) -> bool {
    let radius = traversal.proximity;
    let vertical = traversal.max_vertical_delta;
    traversal.transport != EntityId(0)
        && transfer.transport == traversal.transport
        && safe_local_waypoint(current, stop, vertical)
        && safe_local_waypoint(Some(transfer.platform_position), stop, vertical)
        && safe_local_waypoint(current, transfer.next_step, vertical)
        && near(current, stop, radius)
        && near(Some(transfer.platform_position), stop, radius)
        && near(current, transfer.next_step, radius)
        && near(Some(transfer.next_step), stop, radius)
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
    same_map_position(current, waypoint).is_some_and(|position| {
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
    fn detach_far_from_authored_stop_does_not_route_back_to_the_dock() {
        let progress = TransportProgress {
            phase: TransportPhase::Riding,
            observations: 1,
        };
        let observed = TransportState {
            attached: Some(false),
            ..Default::default()
        };
        let step = advance_transport(traversal(8), progress, Some(pos(100.0, 0.0)), &observed);
        assert_eq!(step.action, TransportAction::Blocked);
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
        let waiting = advance_transport_with_evidence(
            spec,
            TransportProgress {
                phase: TransportPhase::AwaitBoarding,
                observations: 0,
            },
            Some(pos(0.0, 0.0)),
            &no_relative_pose,
            TransportEvidence {
                fresh_observation: true,
                ..Default::default()
            },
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

    fn grounded() -> TransportState {
        TransportState {
            attached: Some(false),
            ..Default::default()
        }
    }

    fn passenger(id: EntityId) -> TransportState {
        TransportState {
            attached: Some(true),
            transport: Some(id),
            relative_position: Some(Vec3::default()),
            relative_orientation: Some(0.),
            transport_time: Some(1),
        }
    }

    fn verified_transfer(id: EntityId, stop: WorldPosition) -> VerifiedTransportTransfer {
        VerifiedTransportTransfer {
            transport: id,
            platform_position: stop,
            next_step: stop,
        }
    }

    #[test]
    fn repeated_scheduler_ticks_do_not_exhaust_observation_budget() {
        let spec = traversal(1);
        let state = grounded();
        let mut progress = TransportProgress::default();
        for _ in 0..3000 {
            let result = advance_transport(spec, progress, Some(spec.boarding_point), &state);
            assert_eq!(result.action, TransportAction::WaitForBoarding);
            progress = result.progress;
        }
        assert_eq!(progress.observations, 0);
        let first_observation = advance_transport_with_evidence(
            spec,
            progress,
            Some(spec.boarding_point),
            &state,
            TransportEvidence {
                fresh_observation: true,
                ..Default::default()
            },
        );
        assert_eq!(first_observation.action, TransportAction::WaitForBoarding);
        assert_eq!(first_observation.progress.observations, 1);
    }

    #[test]
    fn verifies_both_transfer_steps_without_predicting_attachment_or_arrival() {
        let spec = traversal(8);
        let mut board = verified_transfer(spec.transport, spec.boarding_point);
        board.platform_position = pos(0.75, 0.0);
        board.next_step = board.platform_position;
        let mut exit = verified_transfer(spec.transport, spec.exit_point);
        exit.platform_position = pos(9.5, 0.0);
        let evidence = TransportEvidence {
            fresh_observation: true,
            boarding: Some(board),
            exit: Some(exit),
        };
        let first = advance_transport_with_evidence(
            spec,
            TransportProgress::default(),
            Some(spec.boarding_point),
            &grounded(),
            evidence,
        );
        assert_eq!(first.action, TransportAction::BoardTransport);
        assert_eq!(first.progress.phase, TransportPhase::AwaitBoarding);
        let no_new_observation = TransportEvidence {
            fresh_observation: false,
            ..evidence
        };
        let waiting = advance_transport_with_evidence(
            spec,
            first.progress,
            Some(board.next_step),
            &grounded(),
            no_new_observation,
        );
        assert_eq!(waiting.action, TransportAction::WaitForBoarding);
        let on_board = passenger(spec.transport);
        let riding = advance_transport_with_evidence(
            spec,
            waiting.progress,
            Some(board.next_step),
            &on_board,
            evidence,
        );
        assert_eq!(riding.action, TransportAction::WaitForRide);
        assert_eq!(riding.progress.phase, TransportPhase::Riding);
        let disembark = advance_transport_with_evidence(
            spec,
            riding.progress,
            Some(exit.platform_position),
            &on_board,
            evidence,
        );
        assert_eq!(disembark.action, TransportAction::DisembarkTransport);
        assert_eq!(disembark.progress.phase, TransportPhase::Riding);
        let still_attached = advance_transport_with_evidence(
            spec,
            disembark.progress,
            Some(exit.next_step),
            &on_board,
            no_new_observation,
        );
        assert_eq!(still_attached.action, TransportAction::WaitForRide);
        let detached = advance_transport_with_evidence(
            spec,
            still_attached.progress,
            Some(exit.next_step),
            &grounded(),
            evidence,
        );
        assert_eq!(detached.action, TransportAction::Complete);
    }

    #[test]
    fn transfer_rejects_wrong_platform_floor_map_and_unsafe_steps() {
        let spec = traversal(8);
        let valid = verified_transfer(spec.transport, spec.boarding_point);
        let wrong_map = WorldPosition {
            map: 2,
            ..spec.boarding_point
        };
        let invalid = [
            VerifiedTransportTransfer {
                transport: EntityId(8),
                ..valid
            },
            VerifiedTransportTransfer {
                transport: EntityId(0),
                ..valid
            },
            VerifiedTransportTransfer {
                platform_position: pos(0., 20.),
                ..valid
            },
            VerifiedTransportTransfer {
                platform_position: pos(5., 0.),
                ..valid
            },
            VerifiedTransportTransfer {
                platform_position: wrong_map,
                ..valid
            },
            VerifiedTransportTransfer {
                next_step: pos(4., 0.),
                ..valid
            },
            VerifiedTransportTransfer {
                next_step: pos(f32::NAN, 0.),
                ..valid
            },
            VerifiedTransportTransfer {
                next_step: wrong_map,
                ..valid
            },
        ];
        for boarding in invalid {
            let result = advance_transport_with_evidence(
                spec,
                TransportProgress::default(),
                Some(spec.boarding_point),
                &grounded(),
                TransportEvidence {
                    fresh_observation: true,
                    boarding: Some(boarding),
                    exit: None,
                },
            );
            assert_eq!(result.action, TransportAction::WaitForBoarding);
        }
        let unknown_attachment = advance_transport_with_evidence(
            spec,
            TransportProgress::default(),
            Some(spec.boarding_point),
            &TransportState::default(),
            TransportEvidence {
                fresh_observation: true,
                boarding: Some(valid),
                exit: None,
            },
        );
        assert_eq!(unknown_attachment.action, TransportAction::WaitForBoarding);
    }

    #[test]
    fn disembark_needs_correct_passenger_pose_and_stop() {
        let mut spec = traversal(8);
        spec.exit_point = pos(10., 20.);
        let evidence = TransportEvidence {
            fresh_observation: true,
            exit: Some(verified_transfer(spec.transport, spec.exit_point)),
            ..Default::default()
        };
        let progress = TransportProgress {
            phase: TransportPhase::Riding,
            observations: 0,
        };
        let wrong_floor = advance_transport_with_evidence(
            spec,
            progress,
            Some(pos(10., 0.)),
            &passenger(spec.transport),
            evidence,
        );
        assert_eq!(wrong_floor.action, TransportAction::WaitForRide);
        let missing_pose = TransportState {
            relative_position: None,
            ..passenger(spec.transport)
        };
        let unknown_pose = advance_transport_with_evidence(
            spec,
            progress,
            Some(spec.exit_point),
            &missing_pose,
            evidence,
        );
        assert_eq!(unknown_pose.action, TransportAction::WaitForRide);
        let foreign_passenger = advance_transport_with_evidence(
            spec,
            progress,
            Some(spec.exit_point),
            &passenger(EntityId(8)),
            evidence,
        );
        assert_eq!(foreign_passenger.action, TransportAction::Blocked);
    }

    #[test]
    fn bounds_observation_retries() {
        let spec = traversal(1);
        let first = advance_transport_with_evidence(
            spec,
            TransportProgress::default(),
            Some(pos(3.0, 0.0)),
            &TransportState::default(),
            TransportEvidence {
                fresh_observation: true,
                ..Default::default()
            },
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
