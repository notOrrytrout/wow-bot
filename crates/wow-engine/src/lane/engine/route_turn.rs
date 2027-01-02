//! Turn toward the first safe route segment while standing still.
use super::*;
use crate::action::spatial::{angular_distance, desired_orientation};
use std::f32::consts::{FRAC_PI_4, PI, TAU};
use wow_navigation::{
    LocomotionMode,
    detour::{LocalVisionFrame, VISION_FOV_DEGREES},
};

#[derive(Clone, Debug, Default)]
pub(super) enum RouteTurn {
    #[default]
    Ready,
    /// Exact static obstruction stopped travel; a checked route and exact step are required.
    Obstruction,
    // The proxy does not echo FaceDirection. Keep the requested angle local
    // to this route and never write it into observed player state.
    Turning {
        requested: f32,
        target: f32,
    },
    Done,
}

impl PendingMovement {
    pub(super) fn next_route_turn(&mut self, player: WorldPosition, next: Vec3) -> Option<f32> {
        let routine = match self.purpose {
            MovementPurpose::ApproachGroundedTarget => {
                matches!(
                    self.route_turn,
                    RouteTurn::Obstruction | RouteTurn::Turning { .. }
                ) || self.resume.as_ref().is_some_and(|command| {
                    crate::action::spatial::npc_front_approach_target(command).is_some()
                })
            }
            MovementPurpose::SearchArea
            | MovementPurpose::GroupFollow(_)
            | MovementPurpose::LocalExploration
            | MovementPurpose::EmptyQuestField(_)
            | MovementPurpose::EmptyQuestHub
            | MovementPurpose::RepairVendor
            | MovementPurpose::RepairFundingVendor
            | MovementPurpose::GearVendor(_)
            | MovementPurpose::BagVendor(_)
            | MovementPurpose::ClassTrainer
            | MovementPurpose::ClassTrainingVendor
            | MovementPurpose::ProfessionTrainer
            | MovementPurpose::Banker
            | MovementPurpose::Mailbox => true,
            _ => false,
        };
        if (!routine && self.short_recovery.is_none())
            || self.resume_origin == PlanOrigin::Recovery
            || self.awaiting_progress
        {
            return None;
        }
        let heading = desired_orientation(player.point, next)?;
        self.route_turn
            .advance(player.orientation, heading, self.last_step.is_none())
    }
}

impl LaneEngine {
    /// Commit the proposed arc slice only after transport queue admission.
    /// A rejected enqueue is not a completed turn and must not advance the
    /// stationary rotation or consume its movement cadence.
    pub(super) async fn dispatch_route_turn(
        &mut self,
        movement: PendingMovement,
        prior_turn: RouteTurn,
        orientation: f32,
        step_started_at: Instant,
    ) -> bool {
        let movement_id = movement.runtime.id;
        self.pending_movement = Some(movement);
        let running = self
            .propose_command(GameplayCommand::FaceDirection { orientation }, false)
            .await;
        if let Some(current) = self.pending_movement.as_mut()
            && current.runtime.id == movement_id
        {
            if self.last_dispatch == DispatchOutcome::Sent {
                current.last_step = Some(step_started_at);
                if matches!(current.route_turn, RouteTurn::Done)
                    && let Some(review) = current.initial_turn_review.as_deref_mut()
                    && let Some(receipt) = self.physical_facing
                {
                    review.final_action = Some(receipt.action);
                }
            } else {
                current.route_turn = prior_turn;
            }
        }
        running
    }
}

impl RouteTurn {
    fn advance(&mut self, observed: f32, heading: f32, first: bool) -> Option<f32> {
        let (from, target) = match std::mem::replace(self, Self::Done) {
            Self::Obstruction
                if observed.is_finite()
                    && heading.is_finite()
                    && angular_distance(observed, heading) >= 0.25 =>
            {
                (observed, heading)
            }
            Self::Ready
                if first
                    && observed.is_finite()
                    && heading.is_finite()
                    && angular_distance(observed, heading) + 1e-6 >= FRAC_PI_4 =>
            {
                (observed, heading)
            }
            Self::Turning { requested, target } if angular_distance(target, heading) < 0.1 => {
                (requested, target)
            }
            _ => return None,
        };
        let mut delta = (target - from).rem_euclid(TAU);
        if delta > PI {
            delta -= TAU;
        }
        let limit = PI * MOVEMENT_STEP_INTERVAL.as_secs_f32();
        if delta.abs() <= limit + 1e-5 {
            return Some(target);
        }
        // Distribute the remaining rotation evenly to avoid a small final
        // correction that consumes a full movement interval.
        let intervals = ((delta.abs() - 1e-5) / limit).ceil();
        let requested = (from + delta / intervals).rem_euclid(TAU);
        *self = Self::Turning { requested, target };
        Some(requested)
    }
}

/// One optional comparison at an untravelled ordinary departure. The old
/// checked strip remains installed until an independent onward proof wins.
/// A requested turn is not a written heading and does not refresh position.
#[derive(Clone, Debug)]
pub(super) struct InitialTurnReview {
    pub(super) request: wow_navigation::GroundStaticJoinRequest,
    pub(super) raw: wow_navigation::PlannedRoute,
    pub(super) first: wow_navigation::CheckedGroundHorizon,
    revision: u64,
    work: QuestWorkId,
    movement: MovementId,
    world: QuestReceiptContext,
    pose_time: u32,
    pub(super) final_action: Option<ActionId>,
    pub(super) written: Option<f32>,
    pub(super) in_flight: bool,
    survey_assets: Option<wow_navigation::VisionAssetEvidence>,
}

impl InitialTurnReview {
    pub(super) fn new(
        engine: &LaneEngine,
        movement: &PendingMovement,
        controller: &wow_navigation::MovementController,
        request: wow_navigation::GroundStaticJoinRequest,
        raw: wow_navigation::PlannedRoute,
        first: wow_navigation::CheckedGroundHorizon,
    ) -> Option<Self> {
        Some(Self {
            request,
            raw,
            first,
            revision: controller.installed_route_revision()?,
            work: movement.work.id,
            movement: movement.runtime.id,
            world: QuestReceiptContext::capture(&engine.state),
            pose_time: engine.state.authoritative.position.client_time,
            final_action: None,
            written: None,
            in_flight: false,
            survey_assets: None,
        })
    }

    pub(super) fn current(
        &self,
        engine: &LaneEngine,
        movement: &PendingMovement,
        player: WorldPosition,
    ) -> bool {
        self.movement == movement.runtime.id
            && self.work == movement.work.id
            && engine
                .current_work
                .as_ref()
                .is_some_and(|w| w.id == self.work)
            && self.world.world_entry.is_some()
            && self.world == QuestReceiptContext::capture(&engine.state)
            && self.world.matches(&engine.state)
            && engine
                .state
                .mission
                .permissions
                .contains(PermissionSet::MOVE)
            && movement.destination_map_known
            && movement.destination.map == player.map
            && movement.floor_transition.is_none()
            && movement.abbey_ingress.is_none()
            && matches!(movement.search_detour, SearchDetour::Direct)
            && self.request.current == player
            && self.request.destination == movement.route_target()
            && self.request.acceptable_range == movement.acceptable_range
            && self.pose_time == engine.state.authoritative.position.client_time
            && !movement.awaiting_progress
            && movement.lifecycle.dispatched.is_none()
            && engine.pending_physical_step.is_none()
            && engine
                .ordinary_ground_prefix_context(movement, LocomotionMode::Ground)
                .is_some_and(|context| {
                    self.request.context.character == context.character
                        && (ValidityStamp {
                            state: context.stamp.state,
                            ..self.request.context.stamp
                        }) == context.stamp
                })
            && engine.separation_pose_evidence(player).is_some()
            && ground_candidate::checked_chain_assets_current(&self.first)
            && (!self.in_flight
                || self
                    .survey_assets
                    .as_ref()
                    .is_some_and(wow_navigation::VisionAssetEvidence::current))
            && engine.movement_controller.as_ref().is_some_and(|c| {
                c.installed_route_revision() == Some(self.revision)
                    && c.route_is_ready(player, movement.route_target())
            })
    }
}

/// An independent survey is relevant only to the angular footprint it
/// observed; outside the fan is Unknown, not obstructed.
pub(super) fn departure_outside_survey(
    frame: &LocalVisionFrame,
    origin: WorldPosition,
    first: &wow_navigation::CheckedGroundHorizon,
) -> bool {
    first
        .segment
        .points()
        .get(1)
        .and_then(|&point| desired_orientation(origin.point, point))
        .is_some_and(|heading| {
            angular_distance(frame.facing, heading) > VISION_FOV_DEGREES.to_radians() / 2.
        })
}

impl LaneEngine {
    /// Consume an exact existing physical-facing write. Never replace the
    /// accepted position or classify a requested orientation as server truth.
    pub(super) fn observe_initial_route_turn(
        &mut self,
        prediction: &LocalMovementPrediction,
        receipt: PhysicalFacingReceipt,
    ) {
        let ProtocolObservation::FacingWritten {
            action, position, ..
        } = &prediction.observation
        else {
            return;
        };
        let Some(movement) = self.pending_movement.as_ref() else {
            return;
        };
        let Some(review) = movement.initial_turn_review.as_deref() else {
            return;
        };
        let Some(player) = self.active_mover_position() else {
            return;
        };
        if review.final_action != Some(*action)
            || review.written.is_some()
            || !matches!(movement.route_turn, RouteTurn::Done)
            || !review.current(self, movement, player)
            || position.point != player.point
            || position.map != player.map
            || !self.local_movement_is_current(prediction)
            || (ValidityStamp {
                state: self.state.stamp().state,
                ..receipt.stamp
            }) != self.state.stamp()
        {
            return;
        }
        if let Some(review) = self
            .pending_movement
            .as_mut()
            .and_then(|m| m.initial_turn_review.as_deref_mut())
        {
            review.written = Some(position.orientation);
            let movement_id = self.pending_movement.as_ref().map(|m| m.runtime.id.0);
            self.diagnostic(DiagnosticStream::Navigation,"movement_post_turn_write",
                serde_json::json!({"movement_id":movement_id,"action_id":action.get(),"written_heading":position.orientation,"source":"exact_local_write"}));
        }
    }

    /// After the existing stationary turn, use the shared current survey and
    /// optional planner budget once. If the survey is absent, stale, busy or
    /// unproved, retain the installed checked incumbent and dispatch normally.
    pub(super) fn service_initial_turn_review(
        &mut self,
        movement: &mut PendingMovement,
        player: WorldPosition,
        controller: &wow_navigation::MovementController,
        risk: &ground_effect_route::GroundRouteRisk,
    ) -> bool {
        let Some(review) = movement.initial_turn_review.as_deref() else {
            return false;
        };
        if !review.current(self, movement, player) || review.written.is_none() {
            movement.initial_turn_review = None;
            return false;
        }
        if review.in_flight {
            // A retired or missing optional worker cannot fence a checked
            // departure. Let the ordinary actor retain the legal incumbent.
            if self.route_job.as_ref().is_some_and(|job| {
                job.post_turn
                    && job.token.movement == movement.runtime.id
                    && job.token.epoch == movement.runtime.epoch
            }) {
                return true;
            }
            movement.initial_turn_review = None;
            return false;
        }
        let Some(context) =
            self.navigation_vision_context(movement, player, LocomotionMode::Ground)
        else {
            movement.initial_turn_review = None;
            return false;
        };
        let Some((frame, _)) = self.local_vision.latest_fresh(context, Instant::now()) else {
            if self
                .local_vision
                .initial_sample_pending(context, Instant::now())
            {
                return true;
            }
            movement.initial_turn_review = None;
            return false;
        };
        let heading = review.written.unwrap();
        if !frame.is_fresh(Instant::now(), player, heading)
            || !frame.far_support_gap_near_route(review.raw.points())
            || self.route_job.is_some()
        {
            movement.initial_turn_review = None;
            return false;
        }
        let Ok(permit) = controller.try_acquire_route_planning_slot() else {
            movement.initial_turn_review = None;
            return false;
        };
        let worker = controller.clone();
        let frame = frame.clone();
        let survey_assets = frame.assets.clone();
        let Some(preview_context) =
            self.ordinary_ground_prefix_context(movement, LocomotionMode::Ground)
        else {
            movement.initial_turn_review = None;
            return false;
        };
        let scope = ground_candidate::CandidateScope {
            request: wow_navigation::GroundStaticJoinRequest {
                context: preview_context,
                ..review.request
            },
            movement: movement.runtime.id.0,
            work: movement.work.id.0,
            installed_revision: Some(review.revision),
        };
        let trail = self.ground_history.trail(movement, preview_context).clone();
        let incumbent = review.first.clone();
        let risk = risk.clone();
        let purpose = movement.purpose;
        let memory = self.local_vision.static_blocks.clone();
        let diagnostics = self.diagnostics.clone();
        let lane = self.state.lane;
        let cancellation = crate::runtime::CancellationToken::new();
        let worker_token = cancellation.clone();
        let task = tokio::task::spawn_blocking(move || -> RouteJobResult {
            let _permit = permit;
            let budget = RouteWorkerQuota::new(OPTIONAL_ROUTE_WORK_CHECKPOINTS);
            let stop = || {
                worker_token.is_cancelled()
                    || !budget.take()
                    || !frame.is_fresh(Instant::now(), player, heading)
                    || worker.installed_route_revision() != scope.installed_revision
            };
            let fallback = || {
                Err(RoutePlanError::Navigation(
                    wow_navigation::NavigationError::RoutePlanningCancelled,
                ))
            };
            let Some((old, failed)) = ground_candidate::inspect_failed_far_continuation(
                &worker, scope, &incumbent, &trail, &risk, &stop,
            ) else {
                return fallback();
            };
            let candidates = frame.far_continuation_candidates(failed.to());
            if let Some(logger) = &diagnostics {
                logger.record(DiagnosticStream::Navigation,lane,"movement_post_turn_continuation_inspected",
                    serde_json::json!({"movement_id":scope.movement,"work_id":scope.work,"origin":player,
                        "written_heading":heading,"goal":scope.request.destination,"failed_from":failed.from(),
                        "failed_to":failed.to(),"scope":failed.scope_name(),"candidates":candidates,"movement_authority":false,
                        "survey_facing":frame.facing,"origin_support":frame.origin_support,
                        "directional":frame.directional_evidence()}));
            }
            for contact in candidates.into_iter().take(4) {
                if stop() {
                    break;
                }
                if memory.rejects(player, contact)
                    || worker
                        .validate_grounded_waypoint(WorldPosition {
                            point: contact,
                            ..player
                        })
                        .is_err()
                {
                    continue;
                }
                let Ok(raw) =
                    worker.plan_ground_route_via(player, contact, scope.request.destination, &stop)
                else {
                    continue;
                };
                if validate_route_candidate(&raw, player, &risk, purpose, None).is_err()
                    || trail.returns(raw.points())
                {
                    continue;
                }
                let Some(first) =
                    worker.checked_ground_horizon(&raw, scope.request, &stop, |from, next| {
                        risk.allows_step(from, next)
                    })
                else {
                    continue;
                };
                let Some(mut admitted) =
                    AdmittedGroundHorizon::history_checked(&trail, first, false, false)
                else {
                    continue;
                };
                let proved = ground_candidate::prove_distinct_far_continuation(
                    &worker,
                    ground_candidate::FarContinuationComparison {
                        scope,
                        incumbent: &old,
                        failed: &failed,
                        via: contact,
                    },
                    &admitted.proof,
                    &trail,
                    &risk,
                    &stop,
                );
                if let Some(logger) = &diagnostics {
                    logger.record(DiagnosticStream::Navigation,lane,"movement_post_turn_continuation_compared",
                        serde_json::json!({"movement_id":scope.movement,"contact":contact,
                            "distinct_checked_onward":proved.is_some(),"actual_install_required":true}));
                }
                if let Some(proof) = proved
                    && !stop()
                {
                    admitted.proof = proof;
                    return Ok((scope.request.destination, raw, false, None, Some(admitted)));
                }
            }
            fallback()
        });
        let review = movement.initial_turn_review.as_deref_mut().unwrap();
        review.in_flight = true;
        review.survey_assets = survey_assets;
        self.route_job = Some(RoutePlanJob {
            token: crate::movement::ReplanToken {
                movement: movement.runtime.id,
                epoch: movement.runtime.epoch,
            },
            stamped: crate::runtime::Stamped {
                stamp: self.state.stamp(),
                value: player,
            },
            cancellation,
            started_at: Instant::now(),
            turning_departure: None,
            giver_context: None,
            post_turn: true,
            task: RoutePlanTask::Ordinary(task),
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn obstruction_turn_uses_checked_heading_even_after_prior_step() {
        let mut turn = RouteTurn::Obstruction;
        assert!(turn.advance(0., 0.5, false).is_some());
        assert!(turn.advance(0., 0.5, false).is_some());
        assert_eq!(turn.advance(0., 0.5, false), None);
        assert_eq!(RouteTurn::Obstruction.advance(0., 0.1, false), None);
    }

    #[tokio::test]
    async fn route_turn_dispatches_only_facing_and_skips_emergency_movement() {
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        let player = WorldPosition::default();
        state.position.player = Some(player);
        let (mut engine, mut proxy) =
            super::super::tests::test_engine(Mission::quest(MissionId(1)), state);
        let work = engine.set_work(QuestWorkKey::AcquireQuest { quest: None });
        let destination = Vec3::new(0., 10., 0.);
        engine.queue_movement(
            destination,
            1.,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );
        let movement = engine.pending_movement.as_mut().unwrap();
        for purpose in [
            MovementPurpose::Escape,
            MovementPurpose::TacticalReposition,
            MovementPurpose::SurvivalApproach,
        ] {
            movement.purpose = purpose;
            assert!(movement.next_route_turn(player, destination).is_none());
        }
        // An unchecked ordinary combat approach cannot pivot by this path.
        movement.purpose = MovementPurpose::ApproachGroundedTarget;
        assert!(movement.next_route_turn(player, destination).is_none());
        // An admitted exact obstruction departure can, including subsequent
        // slices of its shortest arc. An outstanding move still wins.
        movement.route_turn = RouteTurn::Obstruction;
        movement.awaiting_progress = true;
        assert!(movement.next_route_turn(player, destination).is_none());
        movement.awaiting_progress = false;
        let mut movement = engine.pending_movement.take().unwrap();
        let prior = movement.route_turn.clone();
        let orientation = movement.next_route_turn(player, destination).unwrap();
        let sender = engine.proxy.clone();
        let held_slots = sender.try_reserve_many(sender.capacity()).unwrap();
        assert!(
            engine
                .dispatch_route_turn(movement, prior, orientation, Instant::now())
                .await
        );
        assert_eq!(engine.last_dispatch, DispatchOutcome::Rejected);
        let mut movement = engine.pending_movement.take().unwrap();
        assert!(matches!(movement.route_turn, RouteTurn::Obstruction));
        assert!(movement.last_step.is_none());
        assert!(proxy.try_recv().is_err());
        drop(held_slots);
        let prior = movement.route_turn.clone();
        let next = movement.next_route_turn(player, destination).unwrap();
        assert_eq!(orientation, next);
        assert!(
            engine
                .dispatch_route_turn(movement, prior, next, Instant::now())
                .await
        );
        assert_eq!(engine.last_dispatch, DispatchOutcome::Sent);
        assert!(
            matches!(proxy.try_recv(),Ok(WorkerToProxy::Action(action)) if matches!(action.command(),GameplayCommand::FaceDirection{orientation} if (*orientation-PI/10.).abs()<1e-5))
        );
        assert!(proxy.try_recv().is_err());
        assert_eq!(engine.state.authoritative.position.player, Some(player));
        assert!(engine.pending_movement.is_some());
    }

    #[test]
    fn turn_finishes_without_echo_and_uses_short_arc_across_zero() {
        for (from, to, direction) in [(330_f32, 60_f32, 1.), (30., 300., -1.), (0., 180., 1.)] {
            let mut turn = RouteTurn::Ready;
            let mut previous = from.to_radians();
            for tick in 0..(if to == 180. { 10 } else { 5 }) {
                let angle = turn
                    .advance(from.to_radians(), to.to_radians(), tick == 0)
                    .unwrap();
                let delta = (angle - previous + PI).rem_euclid(TAU) - PI;
                assert!((delta.to_degrees() - 18. * direction).abs() < 0.001);
                previous = angle;
            }
            assert_eq!(previous, to.to_radians());
            assert_eq!(
                turn.advance(from.to_radians(), to.to_radians(), false),
                None
            );
        }
    }

    #[test]
    fn uneven_turns_have_no_short_final_correction() {
        for degrees in [45_f32, 91., 179., -91.] {
            let mut turn = RouteTurn::Ready;
            let count = (degrees.abs() / 18.).ceil() as usize;
            for tick in 1..=count {
                let actual = turn.advance(0., degrees.to_radians(), tick == 1).unwrap();
                let expected = degrees.to_radians() * tick as f32 / count as f32;
                assert!(angular_distance(actual, expected) < 1e-5);
            }
            assert_eq!(turn.advance(0., degrees.to_radians(), false), None);
        }
    }

    #[test]
    fn shallow_bends_running_routes_and_changed_segments_do_not_pivot() {
        assert_eq!(RouteTurn::Ready.advance(0., 0.3, true), None);
        assert_eq!(RouteTurn::Ready.advance(0., PI, false), None);
        let mut turn = RouteTurn::Ready;
        assert!(turn.advance(0., PI, true).is_some());
        assert_eq!(turn.advance(0., 0., false), None);
    }
}
