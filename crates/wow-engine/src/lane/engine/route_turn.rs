//! Turn toward the first safe route segment while standing still.
use super::*;
use crate::action::spatial::{angular_distance, desired_orientation};
use std::f32::consts::{FRAC_PI_4, PI, TAU};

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
