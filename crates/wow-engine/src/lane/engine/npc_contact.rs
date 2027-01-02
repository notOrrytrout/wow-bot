//! A projected NPC standoff is not a checked feet contact. Near a failed
//! quest turn-in approach, preserve the observed giver and prove an existing
//! alternate standoff before selecting it or resuming the interaction.
use super::*;
use crate::action::spatial::{self, QuestContact};
use wow_navigation::{CheckedGroundHorizon, GroundObservedContinuation, GroundStaticJoinRequest};

#[derive(Clone, Copy, Debug)]
pub(super) struct Target {
    quest: u32,
    giver: EntityId,
    entry: u32,
    position: WorldPosition,
    stamp: ValidityStamp,
    character: u64,
    world: StateRevision,
}

impl Target {
    pub(super) fn capture(engine: &LaneEngine, movement: &PendingMovement) -> Option<Self> {
        let (quest, giver) = movement.exact_turn_in_giver()?;
        let state = &engine.state.authoritative;
        let target = Self {
            quest,
            giver,
            entry: state.entities.0.get(&giver)?.entry,
            position: state.entities.0.get(&giver)?.position?,
            stamp: engine.state.stamp(),
            character: state.session.character_guid?,
            world: state.session.world_entry_revision?,
        };
        target.current(&engine.state).then_some(target)
    }
    pub(super) fn current(self, lane: &LaneState) -> bool {
        let s = &lane.authoritative;
        let now = lane.stamp();
        (ValidityStamp {
            state: now.state,
            ..self.stamp
        } == now)
            && s.session.character_guid == Some(self.character)
            && s.session.world_entry_revision == Some(self.world)
            && s.session.in_world
            && !s.session.awaiting_world_entry
            && lane.runnable()
            && lane.activation == ActivationStage::Act
            && lane
                .mission
                .permissions
                .contains(PermissionSet::QUEST | PermissionSet::MOVE)
            && s.control.mover.is_none()
            && s.transport.attached != Some(true)
            && s.position
                .player
                .is_some_and(|p| p.map == self.position.map)
            && self.position.point.is_finite()
            && self.position.orientation.is_finite()
            && s.quests.active.get(&self.quest).is_some_and(|q| q.complete)
            && s.entities.0.get(&self.giver).is_some_and(|e| {
                e.kind == wow_state::entities::EntityKind::Unit
                    && e.entry == self.entry
                    && self.entry != 0
                    && e.interactable
                    && !e.hostile
                    && !e.is_dead()
                    && e.position == Some(self.position)
            })
    }
    pub(super) fn near(self, origin: WorldPosition) -> bool {
        origin.map == self.position.map
            && origin.point.distance(self.position.point) <= spatial::TURN_IN_INTERACTION_MAX_RANGE
            && (origin.point.z - self.position.point.z).abs()
                <= NEARBY_QUEST_INTERACTION_MAX_VERTICAL_YARDS
    }
    /// Planning a complete, checked local approach is not interaction range.
    /// Keep the actual contact/interaction checks on the existing near gate.
    pub(super) fn planning_near(self, origin: WorldPosition) -> bool {
        origin.map == self.position.map
            && origin.point.distance(self.position.point)
                <= wow_navigation::detour::VISION_NEAR_RANGE_YARDS
            && (origin.point.z - self.position.point.z).abs()
                <= NEARBY_QUEST_INTERACTION_MAX_VERTICAL_YARDS
    }
    pub(super) fn admits_departure(
        self,
        lane: &LaneState,
        movement: &PendingMovement,
        planned: WorldPosition,
        actual: WorldPosition,
        point: Vec3,
        proof: &CheckedGroundHorizon,
    ) -> bool {
        self.current(lane)
            && self.matches_work(movement)
            && movement.resume_origin == PlanOrigin::SystemPolicy
            && movement.runtime.epoch == lane.movement_epoch
            && planned.map == actual.map
            && planned.point == actual.point
            && lane
                .authoritative
                .position
                .player
                .is_some_and(|p| p.map == actual.map && p.point == actual.point)
            && self.planning_near(actual)
            && proof.segment.points().first() == Some(&actual.point)
            && proof.segment.targets(point)
            && !proof.segment.requires_replan_at_end()
            && proof.captured_assets_current()
            && self.near(proof.endpoint)
            && spatial::quest_contact_position_valid(proof.endpoint, &self.contact(point))
    }
    pub(super) fn matches_work(self, movement: &PendingMovement) -> bool {
        movement.exact_turn_in_giver() == Some((self.quest, self.giver))
    }
    pub(super) fn front_requires_move(self, player: WorldPosition) -> bool {
        spatial::npc_front_approach_point(self.position, spatial::NPC_FRONT_STANDOFF).is_some_and(
            |front| {
                (player.point.x - front.x).hypot(player.point.y - front.y)
                    > spatial::TURN_IN_NPC_FRONT_TOLERANCE
            },
        )
    }
    pub(super) fn quest_key(self) -> QuestWorkKey {
        QuestWorkKey::TurnIn { quest: self.quest }
    }
    pub(super) fn contact(self, point: Vec3) -> QuestContact {
        QuestContact {
            quest: self.quest,
            giver: self.giver,
            target: self.position,
            point,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Selected {
    pub target: Target,
    pub point: Vec3,
    pub proof: Box<CheckedGroundHorizon>,
    // An owned, settled physical step on this selected route, not a mere
    // transport ACK, nor a speculative projected endpoint.
    pub receipt: Option<WorldPosition>,
}

impl Selected {
    pub(super) fn current(&self, lane: &LaneState) -> bool {
        self.target.current(lane) && self.proof.captured_assets_current()
    }
    pub(super) fn arrival(&self, lane: &LaneState) -> Option<QuestContact> {
        let player = lane.authoritative.position.player?;
        let receipt = self.receipt?;
        let contact = self.target.contact(self.point);
        (self.current(lane)
            && self.target.near(player)
            && !lane.authoritative.position.moving
            && receipt.map == player.map
            && receipt.point == player.point
            && spatial::quest_contact_position_valid(player, &contact))
        .then_some(contact)
    }
}

/// A projected contact originally chosen by the generic movement precondition
/// is only an advisory target. If its terminal checked route ends away from
/// the nominal front, preserve its exact proof for the same receipt handoff.
pub(super) fn requested_terminal(
    movement: &PendingMovement,
    proof: &CheckedGroundHorizon,
    lane: &LaneState,
) -> Option<Box<Selected>> {
    let (target, point) = movement.requested_npc_contact?;
    if !target.current(lane)
        || !target.matches_work(movement)
        || movement.destination.point != point
        || movement.route_target() != point
        || movement.short_recovery.is_some()
        || movement.floor_transition.is_some()
        || movement.abbey_ingress.is_some()
        || !proof.segment.targets(point)
        || proof.segment.requires_replan_at_end()
        || !proof.captured_assets_current()
        || !target.near(proof.endpoint)
        || !target.front_requires_move(proof.endpoint)
        || !spatial::quest_contact_position_valid(proof.endpoint, &target.contact(point))
    {
        return None;
    }
    Some(Box::new(Selected {
        target,
        point,
        proof: Box::new(proof.clone()),
        receipt: None,
    }))
}

/// Exact current primary obstruction, not a speculative bad endpoint or an
/// absent mesh sample. This inspection has no movement authority of its own.
pub(super) fn front_blocked(
    controller: &wow_navigation::MovementController,
    request: GroundStaticJoinRequest,
    straightness: f32,
    risk: &ground_effect_route::GroundRouteRisk,
    stop: &(dyn Fn() -> bool + Sync),
) -> bool {
    let Ok(raw) = controller.plan_route_cancellable_with_straightness(
        request.current,
        request.destination,
        straightness,
        stop,
    ) else {
        return false;
    };
    let mut diagnostic = wow_navigation::GroundHorizonDiagnostic::default();
    let mut proof = controller.checked_ground_horizon_observed(
        &raw,
        request,
        stop,
        |from, next| risk.allows_step(from, next),
        &mut diagnostic,
    );
    let observation = wow_navigation::GroundCandidateObservation::from_checked(
        request,
        proof.as_ref(),
        Some(&diagnostic),
        stop(),
    );
    if !matches!(observation.continuation, GroundObservedContinuation::KnownNegative(key)
        if matches!(key.kind, wow_navigation::GroundKnownNegativeKind::StaticBlocked | wow_navigation::GroundKnownNegativeKind::SeparationOnly))
        || stop()
    {
        return false;
    }
    // A checked prefix can end at a current typed obstruction just as a
    // zero-prefix attempt can. Revalidate that exact continuation, not an
    // inferred obstacle, before allowing a local contact review.
    proof.as_mut().is_none_or(|first| {
        controller.revalidate_candidate_continuation(request, first, observation.continuation, stop)
    }) && !stop()
}

/// This bounded branch is only called when the existing near-giver approach
/// has no admissible strict horizon. Prefer the original when it works. A
/// projected point, unknown horizon or separating step cannot win. Retain the
/// normal fixed candidate order and current history/risk/asset proof.
pub(super) fn alternate(
    controller: &wow_navigation::MovementController,
    target: Target,
    request: GroundStaticJoinRequest,
    path_straightness: f32,
    trail: &ground_history::Trail,
    risk: &ground_effect_route::GroundRouteRisk,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<(Vec3, wow_navigation::PlannedRoute, AdmittedGroundHorizon)> {
    if !target.planning_near(request.current)
        || !request.use_3d_arrival
        || request.acceptable_range != spatial::TURN_IN_NPC_FRONT_TOLERANCE
    {
        return None;
    }
    for nominal in spatial::npc_approach_points(target.position, spatial::NPC_FRONT_STANDOFF) {
        if stop() {
            return None;
        }
        let Ok(projected) = controller.project_grounded_waypoint(WorldPosition {
            point: nominal,
            ..target.position
        }) else {
            continue;
        };
        let point = projected.point;
        // Retain the selected point only for the same actual observed NPC.
        // This also rejects candidates on the wrong floor or out of range.
        if point == request.destination
            || !target.near(projected)
            || !spatial::quest_contact_position_valid(projected, &target.contact(point))
        {
            continue;
        }
        let Ok(plan) = controller.plan_route_cancellable_with_straightness(
            request.current,
            point,
            path_straightness,
            stop,
        ) else {
            continue;
        };
        if validate_route_candidate(
            &plan,
            request.current,
            risk,
            MovementPurpose::ApproachGroundedTarget,
            None,
        )
        .is_err()
        {
            continue;
        }
        let request = GroundStaticJoinRequest {
            destination: point,
            ..request
        };
        let mut diagnostic = wow_navigation::GroundHorizonDiagnostic::default();
        let Some(proof) = controller.checked_ground_horizon_observed(
            &plan,
            request,
            stop,
            |from, next| risk.allows_step(from, next),
            &mut diagnostic,
        ) else {
            continue;
        };
        if stop()
            || !proof.captured_assets_current()
            || proof.segment.requires_replan_at_end()
            || wow_navigation::GroundCandidateObservation::from_checked(
                request,
                Some(&proof),
                None,
                false,
            )
            .continuation
                != GroundObservedContinuation::Arrived
            || !target.near(proof.endpoint)
            || !spatial::quest_contact_position_valid(proof.endpoint, &target.contact(point))
            || !risk.allows_route(request.current, proof.segment.points())
            || trail.repeats_failure(proof.segment.points())
        {
            continue;
        }
        let Some(mut admitted) = AdmittedGroundHorizon::history_checked(
            trail,
            proof,
            trail.returns(plan.points()),
            false,
        ) else {
            continue;
        };
        admitted.npc_contact = Some(target);
        return Some((point, plan, admitted));
    }
    None
}

impl LaneEngine {
    pub(super) fn current_quest_contact(
        &self,
        snapshot: &Snapshot,
        command: &GameplayCommand,
    ) -> Option<QuestContact> {
        let selected = self.arrived_npc_contact.as_ref()?;
        let contact = selected.arrival(&self.state)?;
        if self.pending_movement.is_some()
            || self.pending_owned_stop.is_some()
            || self.pending_physical_step.is_some()
            || self.world_transfer_held
            || self.short_recovery_combat_active()
            || self
                .state
                .authoritative
                .position
                .player
                .is_some_and(|player| {
                    wow_policy::risk::ground_effects::observed_hostile_ground_effects_from_state(
                        &self.state.authoritative,
                        Millis::wall_clock_now().0,
                    )
                    .position_risk(player)
                        == wow_policy::risk::ground_effects::GroundEffectRisk::Intersects
                })
            || self.los_blocked.contains(&contact.giver)
            || self.server_range_recovery.contains_key(&contact.giver)
            || self.current_work.as_ref().is_some_and(|w| {
                w.key
                    != (QuestWorkKey::TurnIn {
                        quest: contact.quest,
                    })
            })
            || !spatial::arrived_quest_contact(snapshot, command, &contact)
        {
            return None;
        }
        Some(contact)
    }
    pub(super) fn can_interact_here_with_contact(
        &self,
        snapshot: &Snapshot,
        command: &GameplayCommand,
    ) -> bool {
        self.current_quest_contact(snapshot, command).is_some()
            || Self::can_interact_here(snapshot, command)
    }
}
