//! Connect advisory local geometry to the existing grounded route planner.
use super::local_vision::{
    GiverEnvironmentTarget, StationaryVisionKey, VisionContext, VisionOwner, VisionRouteState,
};
use super::*;
use wow_navigation::{
    LocalGeometryFailureKind, LocomotionMode, VisionAssetEvidence, detour::LocalVisionFrame,
};

/// Keep a suggested side opening only until the next normal route admission.
/// It is not a movement step, and can never survive a change of movement owner.
#[derive(Clone, Debug)]
pub(super) struct VisionVia {
    origin: WorldPosition,
    sampled_at: Instant,
    assets: Option<VisionAssetEvidence>,
    point: Vec3,
    goal: Vec3,
    authority: VisionOwner,
    stationary: Option<StationaryVisionKey>,
}

impl VisionVia {
    fn fresh_point(
        &self,
        current: WorldPosition,
        goal: Vec3,
        authority: VisionOwner,
        now: Instant,
    ) -> Option<Vec3> {
        (self.goal == goal
            && self.authority == authority
            && now >= self.sampled_at
            && self
                .assets
                .as_ref()
                .map_or(cfg!(test), VisionAssetEvidence::current)
            && current.map == self.origin.map
            && current.point.is_finite()
            && self.origin.point.is_finite()
            && self.point.is_finite()
            && current.point == self.origin.point)
            .then_some(self.point)
    }
}

#[derive(Clone, Copy)]
pub(super) struct ObservedVisionPose {
    player: EntityId,
    position: WorldPosition,
    client_time: u32,
    observed_at: Instant,
    provenance: MovementProvenance,
}

/// Snapshot of the unchanged, accepted stationary operational pose. This
/// is not a fresh vision frame or a new server observation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct SeparationPoseEvidence {
    player: EntityId,
    position: WorldPosition,
    client_time: u32,
    provenance: MovementProvenance,
    authority: ValidityStamp,
    settled_stop: Option<SeparationStopIdentity>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct SeparationStopIdentity {
    started: Instant,
    client_time: u32,
    authority: ValidityStamp,
    character: Option<u64>,
    map: Option<u32>,
    mover: Option<EntityId>,
}

impl From<MovementHandoff> for SeparationStopIdentity {
    fn from(handoff: MovementHandoff) -> Self {
        Self {
            started: handoff.started,
            client_time: handoff.client_time,
            authority: ValidityStamp {
                state: Default::default(),
                ..handoff.stamp
            },
            character: handoff.character,
            map: handoff.map,
            mover: handoff.controlled_mover,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct SeparationOriginEvidence {
    pose: SeparationPoseEvidence,
    pending_stop: Option<SeparationStopIdentity>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VisionContextUnavailable {
    NoMovement,
    NoPlayer,
    IneligibleMovement,
    StalePose,
    NoController,
    NoHeading,
}

impl VisionContextUnavailable {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::NoMovement => "no_movement",
            Self::NoPlayer => "no_player",
            Self::IneligibleMovement => "ineligible_movement",
            Self::StalePose => "stale_pose",
            Self::NoController => "no_controller",
            Self::NoHeading => "no_heading",
        }
    }
}

impl LaneEngine {
    /// Use the same canonical player movement observations and wrap-aware
    /// timestamp comparison as progression tracking. A stale local position
    /// must not acquire a fresh vision timestamp. Genuine changed server
    /// corrections take precedence over the prior locally projected pose.
    pub(super) fn observe_vision_player_pose(
        &mut self,
        position: WorldPosition,
        client_time: u32,
        server_pose: bool,
    ) {
        let Some(player) = self.authoritative_player_id() else {
            return;
        };
        if !self.state.authoritative.session.in_world
            || !position.point.is_finite()
            || !position.orientation.is_finite()
        {
            return;
        }
        // The reducer already retains the exact operational provenance. The
        // explicit server flag also covers authoritative world-entry poses.
        // Never upgrade an unspecified non-server observation to server.
        let provenance = if server_pose {
            MovementProvenance::Server
        } else if self.state.authoritative.position.player == Some(position)
            && self.state.authoritative.position.client_time == client_time
            && self.state.authoritative.position.provenance.is_prediction()
        {
            self.state.authoritative.position.provenance
        } else {
            MovementProvenance::Unknown
        };
        // The first accepted real-client write after a control fence may
        // establish a different client clock. Reuse its already accepted
        // envelope and current reducer state, not a second timestamp gate
        // against the former server clock. This is still client prediction.
        let accepted_player_write = provenance == MovementProvenance::PlayerPrediction
            && self.last_local_movement
                == Some((
                    player,
                    self.state.ownership,
                    self.state.movement_epoch,
                    client_time,
                ))
            && self.state.authoritative.position.player == Some(position)
            && self.state.authoritative.position.client_time == client_time;
        if self.observed_vision_pose.is_none_or(|previous| {
            previous.player != player
                || (server_pose && previous.position != position)
                || (server_pose
                    && previous.client_time == client_time
                    && previous.provenance != MovementProvenance::Server)
                || (accepted_player_write
                    && (previous.position != position
                        || previous.client_time != client_time
                        || previous.provenance != provenance))
                || player_client_time_is_newer(client_time, previous.client_time)
        }) {
            self.observed_vision_pose = Some(ObservedVisionPose {
                player,
                position,
                client_time,
                observed_at: Instant::now(),
                provenance,
            });
        }
    }

    /// Current accepted player evidence is independent of whether a forward
    /// route heading exists. An exact contact has no directional vision fan.
    fn matching_navigation_player_pose(&self, player: WorldPosition) -> Option<ObservedVisionPose> {
        let pose = self.observed_vision_pose?;
        if !self.state.authoritative.session.in_world
            || Some(pose.player) != self.authoritative_player_id()
            || pose.position != player
            || pose.client_time != self.state.authoritative.position.client_time
        {
            return None;
        }
        Some(pose)
    }

    fn fresh_navigation_player_pose(&self, player: WorldPosition) -> Option<ObservedVisionPose> {
        self.matching_navigation_player_pose(player)
            .filter(|pose| pose.provenance != MovementProvenance::Unknown)
    }

    /// Control authority and accepted physical observations have different lives.
    /// Keep only a stationary, exact current server or real-client observation
    /// when control changes. A survey is always acquired under the new owner;
    /// no former survey, route, stop receipt or action authority is retained.
    pub(super) fn retain_stationary_navigation_pose_on_control_change(&mut self) {
        let state = &self.state.authoritative;
        let retained = state.position.player.and_then(|player| {
            if self.world_transfer_held
                || state.session.awaiting_world_entry
                || !state.session.in_world
                || state.control.mover.is_some()
                || state.transport.attached == Some(true)
                || state.position.moving
                || wow_state::position::has_movement_flags(state.position.flags)
                || LocomotionMode::from_server_flags(false, state.position.flags)
                    != LocomotionMode::Ground
                || !player.point.is_finite()
                || !player.orientation.is_finite()
            {
                return None;
            }
            self.matching_navigation_player_pose(player).filter(|pose| {
                pose.provenance == state.position.provenance
                    && matches!(
                        pose.provenance,
                        MovementProvenance::Server | MovementProvenance::PlayerPrediction
                    )
            })
        });
        self.observed_vision_pose = retained;
    }

    /// Record only an existing, exact, settled owned stop. Do not refresh
    /// the observation time or turn a local prediction into server evidence.
    pub(super) fn note_separation_settled_owned_stop(&mut self, handoff: MovementHandoff) {
        let state = &self.state.authoritative;
        let Some(position) = state.position.player else {
            return;
        };
        let Some(player) = self.authoritative_player_id() else {
            return;
        };
        if matches!(
            state.position.provenance,
            MovementProvenance::Server | MovementProvenance::BotPrediction
        ) && !state.position.moving
            && !wow_state::position::has_movement_flags(state.position.flags)
        {
            self.settled_separation_pose = Some(Box::new(SeparationPoseEvidence {
                player,
                position,
                client_time: state.position.client_time,
                provenance: state.position.provenance,
                authority: ValidityStamp {
                    state: Default::default(),
                    ..self.state.stamp()
                },
                settled_stop: Some(handoff.into()),
            }));
        }
    }

    fn separation_canonical_pose(&self, player: WorldPosition) -> Option<SeparationPoseEvidence> {
        let state = &self.state.authoritative;
        let player_id = self.authoritative_player_id()?;
        if !state.session.in_world
            || state.position.player != Some(player)
            || self.pending_facing.is_some()
            || state.control.mover.is_some()
            || state.transport.attached == Some(true)
            || self.world_transfer_held
            || !self.state.runnable()
            || self.state.activation != ActivationStage::Act
            || self.short_recovery_combat_active()
            || state.group.lifecycle != wow_state::group::GroupLifecycle::Solo
        {
            return None;
        }
        Some(SeparationPoseEvidence {
            player: player_id,
            position: player,
            client_time: state.position.client_time,
            provenance: state.position.provenance,
            authority: ValidityStamp {
                state: Default::default(),
                ..self.state.stamp()
            },
            settled_stop: None,
        })
    }

    /// Exact stationary authority, not a fresh vision survey. A predictive
    /// stop is only accepted if the existing owned-stop settlement recorded
    /// the same canonical observation under the same authority.
    pub(super) fn separation_pose_evidence(
        &self,
        player: WorldPosition,
    ) -> Option<SeparationPoseEvidence> {
        let evidence = self.separation_canonical_pose(player)?;
        let state = &self.state.authoritative;
        if state.position.moving
            || wow_state::position::has_movement_flags(state.position.flags)
            || self.pending_owned_stop.is_some()
        {
            return None;
        }
        if let Some(settled) = self.settled_separation_pose.as_deref()
            && (SeparationPoseEvidence {
                settled_stop: None,
                ..*settled
            }) == evidence
        {
            return Some(*settled);
        }
        if evidence.provenance.is_server() {
            let pose = self.matching_navigation_player_pose(player)?;
            if pose.provenance.is_server() {
                return Some(evidence);
            }
        }
        None
    }

    /// Planning may begin while the already requested owned stop is pending.
    /// This is only an advisory origin identity, not stationary permission.
    pub(super) fn capture_separation_origin(
        &self,
        player: WorldPosition,
    ) -> Option<SeparationOriginEvidence> {
        if let Some(pose) = self.separation_pose_evidence(player) {
            return Some(SeparationOriginEvidence {
                pose,
                pending_stop: None,
            });
        }
        let pose = self.separation_canonical_pose(player)?;
        let stop = self.pending_owned_stop.as_ref()?;
        if !stop.same_physical_scope(&self.state)
            || !stop.handoff.authority_matches(self.state.stamp())
            || !matches!(
                pose.provenance,
                MovementProvenance::Server | MovementProvenance::BotPrediction
            )
            || !self
                .matching_navigation_player_pose(player)
                .is_some_and(|observed| observed.provenance == pose.provenance)
        {
            return None;
        }
        Some(SeparationOriginEvidence {
            pose,
            pending_stop: Some(stop.handoff.into()),
        })
    }

    pub(super) fn resolve_separation_origin(
        &self,
        origin: &SeparationOriginEvidence,
        player: WorldPosition,
    ) -> Option<SeparationPoseEvidence> {
        let current = self.separation_pose_evidence(player)?;
        if let Some(stop) = origin.pending_stop {
            (current.settled_stop == Some(stop)
                && current.player == origin.pose.player
                && current.position == origin.pose.position
                && current.authority == origin.pose.authority
                && player_client_time_is_newer(current.client_time, origin.pose.client_time))
            .then_some(current)
        } else {
            (current == origin.pose).then_some(current)
        }
    }

    pub(super) fn separation_pose_diagnostic(&self, player: WorldPosition) -> serde_json::Value {
        let state = &self.state.authoritative;
        serde_json::json!({"canonical":state.position,"requested":player,
            "observed":self.observed_vision_pose.map(|pose|serde_json::json!({
                "player":pose.player,"position":pose.position,"client_time":pose.client_time,
                "provenance":pose.provenance,"age_ms":pose.observed_at.elapsed().as_millis()})),
            "settled_stop":self.settled_separation_pose.as_deref().map(|pose|serde_json::json!({"player":pose.player,"position":pose.position,"client_time":pose.client_time,"provenance":pose.provenance,"stamp":pose.authority,"stop_client_time":pose.settled_stop.map(|stop|stop.client_time)})),
            "stamp":self.state.stamp(),"mover":state.control.mover,"transport":state.transport.attached,
            "pending_stop":self.pending_owned_stop.is_some(),"pending_facing":self.pending_facing.is_some(),
            "world_transfer":self.world_transfer_held,"runnable":self.state.runnable(),
            "activation":format!("{:?}",self.state.activation),"group":format!("{:?}",state.group.lifecycle),
            "combat":self.short_recovery_combat_active()})
    }

    pub(super) fn fresh_navigation_player_provenance(
        &self,
        player: WorldPosition,
    ) -> Option<MovementProvenance> {
        Some(self.fresh_navigation_player_pose(player)?.provenance)
    }

    pub(super) fn navigation_vision_context(
        &self,
        movement: &PendingMovement,
        player: WorldPosition,
        locomotion: LocomotionMode,
    ) -> Option<VisionContext> {
        self.navigation_vision_context_result(movement, player, locomotion)
            .ok()
    }

    pub(super) fn navigation_vision_context_result(
        &self,
        movement: &PendingMovement,
        player: WorldPosition,
        locomotion: LocomotionMode,
    ) -> Result<VisionContext, VisionContextUnavailable> {
        if locomotion != LocomotionMode::Ground
            || self.state.authoritative.control.mover.is_some()
            || self.state.authoritative.transport.attached == Some(true)
            || movement.transport.is_some()
            || self.world_transfer_held
            || !self.state.runnable()
            || self.state.activation != ActivationStage::Act
            || movement.runtime.epoch != self.state.movement_epoch
            || movement.turn_in_danger.is_some()
            || movement.purpose.recovery()
            || matches!(movement.purpose, MovementPurpose::BattlegroundEscort(_))
        {
            return Err(VisionContextUnavailable::IneligibleMovement);
        }
        // A staged ingress has its own exact directional target.
        let independent = movement.abbey_ingress.is_none()
            && self
                .ordinary_ground_prefix_context(movement, locomotion)
                .is_some();
        let observed = self
            .matching_navigation_player_pose(player)
            .ok_or(VisionContextUnavailable::StalePose)?;
        // A stationary local prediction must be bound to its exact settled
        // owned stop. A still-current accepted server pose has no expiry.
        let stationary = if independent && !movement.awaiting_progress {
            self.separation_pose_evidence(player)
                .filter(|proof| {
                    proof.provenance == observed.provenance
                        && proof.client_time == observed.client_time
                })
                .and_then(|proof| {
                    proof.settled_stop.map(|stop| StationaryVisionKey {
                        stop_started: stop.started,
                        stop_client_time: stop.client_time,
                        settled_client_time: proof.client_time,
                    })
                })
        } else {
            None
        };
        if observed.provenance == MovementProvenance::Unknown
            || (observed.provenance == MovementProvenance::BotPrediction
                && !movement.awaiting_progress
                && !self.state.authoritative.position.moving
                && stationary.is_none())
        {
            return Err(VisionContextUnavailable::StalePose);
        }
        let pose = observed;
        let (mut facing, route_revision) = self
            .movement_controller
            .as_ref()
            .ok_or(VisionContextUnavailable::NoController)?
            .local_vision_context_for_survey(player, movement.route_target(), independent)
            .ok_or(VisionContextUnavailable::NoHeading)?;
        if independent
            && let Some(review) = movement.initial_turn_review.as_deref()
            && review.current(self, movement, player)
            && let Some(written) = review.written
        {
            // Exact post-write heading is advisory only; the origin and its
            // accepted physical provenance/timestamp are unchanged.
            facing = written;
        }
        Ok(VisionContext {
            owner: VisionOwner::new(
                movement.runtime.id,
                pose.player,
                self.state.stamp(),
                route_revision,
            ),
            origin: player,
            facing,
            position_observed_at: pose.observed_at,
            position_provenance: pose.provenance,
            independent,
            goal: movement.route_target(),
            semantic_destination: movement.destination,
            acceptable_range: movement.acceptable_range,
            stationary,
        })
    }

    /// Resolve only an exact observed NPC associated with this quest work.
    /// Static marker entries and generic discovery commands provide no NPC
    /// position evidence. The result cannot authorize movement/interaction.
    pub(super) fn quest_giver_environment_target(
        &self,
        movement: &PendingMovement,
        player: WorldPosition,
    ) -> Option<GiverEnvironmentTarget> {
        use wow_state::entities::EntityKind;
        if movement.resume_origin != PlanOrigin::SystemPolicy
            || !movement.destination_map_known
            || movement.destination.map != player.map
            || !matches!(
                movement.purpose,
                MovementPurpose::ApproachGroundedTarget | MovementPurpose::SearchArea
            )
        {
            return None;
        }
        let state = &self.state.authoritative;
        if !state.session.in_world || state.session.awaiting_world_entry {
            return None;
        }
        let (giver, quest) = match (&movement.work.key, movement.resume.as_ref()?) {
            (
                QuestWorkKey::AcquireQuest { quest: work },
                GameplayCommand::AcceptQuest { quest, giver },
            ) if work.is_none_or(|work| work == *quest) => (*giver, Some(*quest)),
            (
                QuestWorkKey::TurnIn { quest: work },
                GameplayCommand::TurnInQuest { quest, giver }
                | GameplayCommand::RequestQuestReward { quest, giver }
                | GameplayCommand::ChooseQuestReward { quest, giver, .. },
            ) if work == quest => (*giver, Some(*quest)),
            (QuestWorkKey::AcquireQuest { quest }, GameplayCommand::Interact(giver))
                if state.quests.giver_status.contains_key(giver)
                    || state.quests.offers.iter().any(|(offered, offer)| {
                        quest.is_none_or(|quest| quest == *offered) && offer.giver == *giver
                    }) =>
            {
                (*giver, *quest)
            }
            (QuestWorkKey::TurnIn { quest }, GameplayCommand::Interact(giver))
                if state.quests.giver_status.contains_key(giver)
                    || state
                        .quests
                        .turn_in
                        .get(quest)
                        .is_some_and(|dialog| dialog.giver == *giver) =>
            {
                (*giver, Some(*quest))
            }
            _ => return None,
        };
        let entity = state.entities.0.get(&giver)?;
        let position = entity.position?;
        if giver == EntityId(0)
            || entity.entry == 0
            || entity.kind != EntityKind::Unit
            || !entity.interactable
            || entity.hostile
            || entity.is_dead()
            || position.map != player.map
            || !position.point.is_finite()
            || !position.orientation.is_finite()
        {
            return None;
        }
        Some(GiverEnvironmentTarget {
            giver,
            entry: entity.entry,
            position,
            quest,
            work: movement.work.id,
            world_entry: state.session.world_entry_revision?,
        })
    }

    pub(super) fn quest_giver_environment_diagnostics(
        &self,
        movement: &PendingMovement,
        pose: Option<WorldPosition>,
    ) -> serde_json::Value {
        use wow_navigation::environment::{EnvironmentSource, LocalEnvironment};
        let target = pose.and_then(|player| self.quest_giver_environment_target(movement, player));
        let observation = pose.zip(target).and_then(|(player, target)| {
            if !self
                .travel_source_proof
                .as_ref()
                .is_some_and(|proof| proof.current())
            {
                return None;
            }
            let locomotion = LocomotionMode::from_server_flags(
                self.state.authoritative.control.mover.is_some(),
                self.state.authoritative.position.flags,
            );
            let context = self.navigation_vision_context(movement, player, locomotion)?;
            self.local_vision
                .latest_giver_environment(context, target, Instant::now())
        });
        let (player, giver, provenance) = observation
            .map_or((None, None, MovementProvenance::Unknown), |sample| {
                (sample.player, sample.giver, sample.player_provenance)
            });
        // No GUID, location, private asset identity or inferred entrance is
        // exported in this advisory classification; Unknown remains explicit.
        serde_json::json!({"basis":"captured_local_static_environment_not_server_phase_or_entrance", "npc_entry":target.map(|target|target.entry),"quest":target.and_then(|target|target.quest),"target_evidence":if target.is_some(){"current_observed_entity"}else{"unknown"},"player_environment":player.map_or(LocalEnvironment::Unknown,|e|e.environment),"player_source":player.map_or(EnvironmentSource::Unknown,|e|e.source),"player_pose_provenance":provenance,"giver_environment":giver.map_or(LocalEnvironment::Unknown,|e|e.environment),"giver_source":giver.map_or(EnvironmentSource::Unknown,|e|e.source)})
    }

    fn vision_candidate_eligible(&self, movement: &PendingMovement) -> bool {
        matches!(movement.search_detour, SearchDetour::Direct)
            && movement.purpose != MovementPurpose::LocalExploration
            && movement.purpose != MovementPurpose::FrostmaneExploration
            && movement.turn_in_danger.is_none()
    }

    fn vision_repair_eligible(&self, movement: &PendingMovement) -> bool {
        self.vision_candidate_eligible(movement)
            && movement.short_recovery.is_none()
            && movement.abbey_ingress.is_none()
            && !self
                .route_job
                .as_ref()
                .is_some_and(|job| !job.task.is_finished())
    }

    /// Service the current survey before starting an ordinary unchecked route.
    /// The caller has already ruled out an installed usable route. This yields
    /// only route admission, not the lane, its mission tick, or its safety work.
    pub(super) fn defer_route_for_initial_survey(
        &self,
        movement: &PendingMovement,
        player: WorldPosition,
    ) -> bool {
        if movement.vision_via.is_some() || !self.vision_repair_eligible(movement) {
            return false;
        }
        self.navigation_vision_context(movement, player, LocomotionMode::Ground)
            .filter(|context| context.independent)
            .is_some_and(|context| {
                self.local_vision
                    .initial_sample_pending(context, Instant::now())
            })
    }

    /// Snapshot advisory evidence for ordinary route admission. The caller may
    /// compare fully validated candidates while this frame remains fresh. Do
    /// not use this hook to replace a progressing installed route or to relax
    /// destination, ownership, cancellation, risk or integrity checks.
    pub(super) fn fresh_vision_route_frame(
        &self,
        movement: &PendingMovement,
        player: WorldPosition,
    ) -> Option<(LocalVisionFrame, f32)> {
        self.fresh_vision_route_frame_result(movement, player).ok()
    }

    pub(super) fn fresh_vision_route_frame_result(
        &self,
        movement: &PendingMovement,
        player: WorldPosition,
    ) -> Result<(LocalVisionFrame, f32), &'static str> {
        let context = self
            .navigation_vision_context_result(movement, player, LocomotionMode::Ground)
            .map_err(VisionContextUnavailable::as_str)?;
        if !(if context.independent {
            self.vision_candidate_eligible(movement)
        } else {
            self.vision_repair_eligible(movement)
        }) {
            return Err("advisory_policy_ineligible");
        }
        let now = Instant::now();
        let (frame, _) = self
            .local_vision
            .latest_fresh(context, now)
            .ok_or_else(|| self.local_vision.sample_status(context, now).0.as_str())?;
        Ok((frame.clone(), context.facing))
    }

    /// Reserve an advisory supplemental attempt only from the same accepted
    /// stationary ordinary movement and current forward survey. The worker
    /// may consume it after forward planning fails, not on a valid route.
    pub(super) fn supplemental_vision_attempt(
        &self,
        movement: &PendingMovement,
        player: WorldPosition,
        frame: &LocalVisionFrame,
    ) -> Option<ground_history::VisionRepairAttempt> {
        let context = self.navigation_vision_context(movement, player, LocomotionMode::Ground)?;
        if !context.independent
            || !self.vision_repair_eligible(movement)
            || movement.awaiting_progress
            || self.separation_pose_evidence(player).is_none()
        {
            return None;
        }
        let key = self.repair_key(
            context,
            frame,
            self.blocked_edge(player),
            ground_history::VisionRepairMode::SupplementalOpening,
            None,
        )?;
        if self.ground_history.repeated_repair(&key) {
            return None;
        }
        let mut attempt = ground_history::VisionRepairAttempt::new(key);
        attempt.sensor_lease = Some(self.local_vision.try_scan_slot()?);
        Some(attempt)
    }

    fn repair_key(
        &self,
        context: VisionContext,
        frame: &LocalVisionFrame,
        blocked: Option<Vec3>,
        mode: ground_history::VisionRepairMode,
        opening: Option<Vec3>,
    ) -> Option<ground_history::VisionRepair> {
        Some(ground_history::VisionRepair::new(
            wow_navigation::GroundPreviewContext {
                stamp: self.state.stamp(),
                character: self.state.authoritative.session.character_guid?,
            },
            context,
            frame,
            self.local_vision.repair_source(context, Instant::now())?,
            blocked,
            mode,
            opening,
        ))
    }

    pub(super) fn blocked_edge(&self, player: WorldPosition) -> Option<Vec3> {
        self.movement_controller
            .as_ref()?
            .current_static_obstruction_segment(player)
            .map(|(_, end)| end)
    }

    fn new_opening(
        &self,
        context: VisionContext,
        blocked: Option<Vec3>,
        frame: &LocalVisionFrame,
        exact: bool,
    ) -> Option<(Vec3, Option<ground_history::VisionRepair>)> {
        use ground_history::VisionRepairMode::*;
        let mode = if exact { ExactOpening } else { StalledOpening };
        let mut candidates = frame.verified_opening_candidates_toward(context.goal);
        // Keep the two-scan advisory fallback only when there is no verified side.
        if !exact && candidates.is_empty() {
            if !frame.verified_heading_blocked(context.facing) {
                return None;
            }
            candidates.push(frame.ranked_openings().into_iter().next()?);
        }
        let mut eligible = candidates
            .into_iter()
            .filter_map(|point| {
                let key = self.repair_key(context, frame, blocked, mode, Some(point));
                // A missing source is not equivalent to a completed attempt.
                // Ordinary independent repair requires actual current evidence.
                if context.independent && key.is_none() {
                    return None;
                }
                (!key
                    .as_ref()
                    .is_some_and(|key| self.ground_history.repeated_repair(key)))
                .then_some((point, key))
            })
            .collect::<Vec<_>>();
        self.local_vision
            .static_blocks
            .filter(context.origin, &mut eligible, |(point, _)| *point);
        eligible.into_iter().next()
    }

    pub(super) async fn try_vision_route_repair(
        &mut self,
        movement: &mut PendingMovement,
        player: WorldPosition,
        locomotion: LocomotionMode,
        route_state: VisionRouteState,
    ) -> bool {
        self.repair_vision_route(movement, player, locomotion, route_state, false)
            .await
    }

    pub(super) async fn repair_vision_route(
        &mut self,
        movement: &mut PendingMovement,
        player: WorldPosition,
        locomotion: LocomotionMode,
        route_state: VisionRouteState,
        step_blocked: bool,
    ) -> bool {
        if !self.vision_repair_eligible(movement) {
            return false;
        }
        let Some(context) = self.navigation_vision_context(movement, player, locomotion) else {
            return false;
        };
        let blocked = self.blocked_edge(player);
        let exact_obstruction = route_state == VisionRouteState::Failed && blocked.is_some();
        let now = Instant::now();
        // A rejected step and a current blocked center give independent evidence.
        // Without a segment witness, retain the ordinary opening history.
        let confirmed_center = step_blocked
            && !exact_obstruction
            && route_state == VisionRouteState::Failed
            && self
                .local_vision
                .latest_fresh(context, now)
                .is_some_and(|(frame, _)| {
                    frame.sampled_at >= movement.retry.last_progress_at
                        && frame.verified_heading_blocked(context.facing)
                });
        let structural_departure = route_state == VisionRouteState::Failed
            && !self.short_recovery_combat_active()
            && !movement.purpose.checks_combat_route_risk()
            && !matches!(movement.purpose, MovementPurpose::GroupFollow(_))
            && self
                .movement_controller
                .as_ref()
                .is_some_and(|c| c.missing_origin_support(player))
            && self.local_vision.should_replan_structural_departure(
                context,
                now,
                movement.retry.last_progress_at,
            );
        let admitted = if structural_departure {
            false
        } else if exact_obstruction || confirmed_center {
            self.local_vision.should_replan_exact_obstruction(
                context,
                now,
                movement.retry.last_progress_at,
            )
        } else {
            self.local_vision.should_replan(
                context,
                now,
                route_state,
                movement.retry.last_progress_at,
            )
        };
        let short_recovery = structural_departure
            || (!admitted
                && exact_obstruction
                && !self.short_recovery_combat_active()
                && !movement.purpose.checks_combat_route_risk()
                && !matches!(movement.purpose, MovementPurpose::GroupFollow(_))
                && self.local_vision.should_replan_short_obstruction(
                    context,
                    now,
                    movement.retry.last_progress_at,
                ));
        if !admitted && !short_recovery {
            return false;
        }
        let Some(authority) = self.vision_via_authority(movement) else {
            return false;
        };
        let evidence = self.local_vision.latest_fresh(context, Instant::now());
        use ground_history::VisionRepairMode::*;
        let (opening, repair_key) = if short_recovery {
            let mode = if structural_departure {
                StructuralDeparture
            } else {
                ShortObstruction
            };
            let key = evidence
                .and_then(|(frame, _)| self.repair_key(context, frame, blocked, mode, None));
            if key
                .as_ref()
                .is_some_and(|key| self.ground_history.repeated_repair(key))
            {
                return false;
            }
            // Structural departure is independently checked by the existing
            // worker even when no survey can establish origin support.
            if key.is_none() && !structural_departure && context.independent {
                return false;
            }
            (None, key)
        } else {
            let Some((frame, _)) = evidence else {
                return false;
            };
            let Some((point, key)) = self.new_opening(context, blocked, frame, exact_obstruction)
            else {
                return false;
            };
            (
                Some(VisionVia {
                    origin: frame.origin,
                    sampled_at: frame.sampled_at,
                    assets: frame.assets.clone(),
                    point,
                    goal: movement.route_target(),
                    authority,
                    stationary: context.stationary,
                }),
                key,
            )
        };
        // Specialized anchored scans without independent asset evidence keep
        // their prior per-operation one-shot policy, never a cross-goal memo.
        if repair_key.is_none() && movement.retry.recovery_started {
            return false;
        }
        let origin_provenance = evidence.map(|(_, provenance)| provenance);
        self.diagnostic(
            DiagnosticStream::Navigation,
            "local_vision_route_repair",
            serde_json::json!({
                "movement_id":movement.runtime.id.0, "map":player.map, "origin":player,
                "destination":movement.destination, "opening":opening.as_ref().map(|hint| hint.point),
                "route_state":format!("{route_state:?}"),
                "confirmed_center":confirmed_center,"exact_static_obstruction":exact_obstruction,"short_recovery":short_recovery,"structural_departure":structural_departure,
                "vision_origin_provenance":origin_provenance,
            }),
        );
        // We only reached here after a failed step or operational progress stall.
        // Neither proves server-observed movement.
        // Stop the old owned movement before requesting a checked alternative;
        // never dispatch the sampled opening itself as a movement command.
        if movement.awaiting_progress || self.state.authoritative.position.moving {
            self.stop_owned_movement(movement, "local_vision_confirmed_obstruction")
                .await;
        }
        self.cancel_route_job();
        if let Some(controller) = &self.movement_controller {
            // Reliable near blockage invalidates only this reusable route;
            // no whole-tile blacklist or persistent geometry mutation.
            controller.invalidate_matching_route(player, movement.route_target());
        }
        self.local_vision.discard_frames();
        movement.reset_route_progress();
        movement.retry.vision_blocked_since = None;
        movement.retry.recovery_started = true;
        movement.vision_via = opening;
        movement.vision_repair =
            repair_key.map(|key| Box::new(ground_history::VisionRepairAttempt::new(key)));
        if short_recovery {
            movement.short_recovery = Some(ShortRecovery {
                origin: player,
                target: None,
                sent: None,
                structural_requested: structural_departure,
                departure: None,
                separation: None,
            });
        }
        if exact_obstruction || confirmed_center || structural_departure {
            movement.route_turn = super::route_turn::RouteTurn::Obstruction;
        }
        self.waiting(
            if exact_obstruction {
                "exact static obstruction; checking a verified connected opening"
            } else {
                "vision observed repeated near-field ground blockage; checking an alternate grounded route"
            }.into(),
        );
        true
    }

    // The corridor revision is intentionally cleared during repair; the
    // original movement, mission, permission, worker, and owner must still match.
    fn vision_via_authority(&self, movement: &PendingMovement) -> Option<VisionOwner> {
        Some(VisionOwner::new(
            movement.runtime.id,
            self.authoritative_player_id()?,
            self.state.stamp(),
            None,
        ))
    }

    pub(super) fn take_vision_via(
        &self,
        movement: &mut PendingMovement,
        player: WorldPosition,
    ) -> Option<Vec3> {
        let hint = movement.vision_via.take()?;
        let context = self.navigation_vision_context(movement, player, LocomotionMode::Ground)?;
        if hint.stationary.is_some() && hint.stationary != context.stationary {
            return None;
        }
        hint.fresh_point(
            player,
            movement.route_target(),
            self.vision_via_authority(movement)?,
            Instant::now(),
        )
    }

    /// Request one stop per contiguous hard local-geometry rejection, even
    /// when advisory evidence is unavailable. This is not proof of a stop.
    /// No unrelated path error or non-owned movement can issue this request.
    pub(super) async fn stop_after_geometry_rejection(
        &mut self,
        movement: &mut PendingMovement,
        locomotion: LocomotionMode,
        error: &wow_navigation::NavigationError,
    ) -> Option<Instant> {
        use wow_navigation::NavigationError::*;
        if !matches!(
            error,
            LocalGeometryBlocked
                | LocalGeometryUnknown
                | LocalGeometryStale
                | LocalGeometryUnavailable
                | FloorDiscontinuity
        ) || locomotion != LocomotionMode::Ground
            || !self.state.runnable()
            || self.state.activation != ActivationStage::Act
            || movement.runtime.epoch != self.state.movement_epoch
            || self.world_transfer_held
            || self.transport_passenger_hold(Some(movement))
        {
            return None;
        }
        let now = Instant::now();
        let first_rejection = movement.retry.vision_blocked_since.is_none();
        let first = *movement.retry.vision_blocked_since.get_or_insert(now);
        if first_rejection
            && (movement.awaiting_progress || self.state.authoritative.position.moving)
        {
            let reason = if matches!(error, LocalGeometryBlocked) {
                "local_vision_blocked_step"
            } else {
                navigation_reason(error)
            };
            self.stop_owned_movement(movement, reason).await;
            movement.awaiting_progress = false;
        }
        Some(first)
    }

    pub(super) async fn wait_for_vision_confirmation(
        &mut self,
        movement: &mut PendingMovement,
        player: WorldPosition,
        locomotion: LocomotionMode,
    ) -> bool {
        if self
            .stop_after_geometry_rejection(
                movement,
                locomotion,
                &wow_navigation::NavigationError::LocalGeometryBlocked,
            )
            .await
            .is_none()
        {
            return false;
        }
        // The exact owned stop receipt remains fenced independently. Optional
        // advisory evidence never delays selecting a distinct validated task.
        if self.movement_controller.as_ref().is_some_and(|controller| {
            controller.local_geometry_failure(player)
                == Some(LocalGeometryFailureKind::StaticObstruction)
        }) {
            let reason = if !self.vision_repair_eligible(movement) {
                "repair_ineligible"
            } else if let Some(context) =
                self.navigation_vision_context(movement, player, locomotion)
            {
                self.local_vision
                    .exact_obstruction_status(context, Instant::now())
            } else if self.observed_vision_pose.is_none() {
                "missing_pose"
            } else {
                "pose_or_ownership_mismatch"
            };
            self.diagnostic(DiagnosticStream::Navigation, "local_vision_repair_not_admitted", serde_json::json!({"movement_id":movement.runtime.id.0,"reason":reason,"origin":player}));
        }
        false
    }

    pub(super) fn local_vision_status(&self) -> serde_json::Value {
        let context = (|| {
            let movement = self
                .pending_movement
                .as_ref()
                .ok_or(VisionContextUnavailable::NoMovement)?;
            let player = self
                .state
                .authoritative
                .position
                .player
                .ok_or(VisionContextUnavailable::NoPlayer)?;
            self.navigation_vision_context_result(
                movement,
                player,
                LocomotionMode::from_server_flags(false, self.active_movement_flags()),
            )
        })();
        match context {
            Ok(context) => {
                let (status, pending_age_ms) =
                    self.local_vision.sample_status(context, Instant::now());
                serde_json::json!({"status": status.as_str(), "pending_age_ms": pending_age_ms})
            }
            Err(reason) => serde_json::json!({"status": "no_context", "reason": reason.as_str()}),
        }
    }

    pub(super) fn local_vision_snapshot(&self) -> Option<serde_json::Value> {
        let movement = self.pending_movement.as_ref()?;
        let player = self.state.authoritative.position.player?;
        let context = self.navigation_vision_context(
            movement,
            player,
            LocomotionMode::from_server_flags(false, self.active_movement_flags()),
        )?;
        let (frame, provenance) = self.local_vision.latest_fresh(context, Instant::now())?;
        Some(serde_json::json!({
            "map":frame.origin.map,"origin":frame.origin,"facing":frame.facing,
            "age_ms":frame.sampled_at.elapsed().as_millis(),"cells":frame.cells,
            "near_radii_yards":wow_navigation::detour::VISION_NEAR_RADII,
            "far_radii_yards":wow_navigation::detour::VISION_FAR_RADII,
            "near_angle_start_degrees":-90,"near_angle_step_degrees":10,
            "far_angle_start_degrees":-85,"far_angle_step_degrees":10,
            "far_columns":wow_navigation::detour::VISION_FAR_COLUMNS,
            "static_clearance":frame.static_clearance,"origin_support":frame.origin_support,
            "surface_anchor_z":frame.surface_anchor_z,"physical_anchor_z":frame.physical_anchor_z,"verified_opening_count":frame.ranked_verified_openings().len(),
            "origin_provenance":provenance,"connected_corridors":frame.ranked_connected_corridors(),"directional_evidence":frame.directional_evidence(),
            "center_clearance_yards":frame.center_clearance_yards,"left_clearance_yards":frame.left_clearance_yards,
            "right_clearance_yards":frame.right_clearance_yards,"verified_center_blocked":frame.verified_center_blocked(),
            "drop_ahead":frame.drop_ahead,"opening":frame.preferred_opening(),
            "recovery_started":movement.retry.recovery_started,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::test_engine;
    use super::*;
    use wow_navigation::{
        MovementController, TerrainSampler,
        detour::{VISION_COLUMNS, VISION_RANGE_YARDS, VISION_ROWS, VisionCell},
    };

    fn fixture() -> (
        LaneEngine,
        mpsc::Receiver<WorkerToProxy>,
        WorldPosition,
        VisionContext,
        Instant,
    ) {
        let player = WorldPosition {
            map: 9999,
            point: Vec3::new(0., 0., 0.),
            orientation: 0.,
        };
        let goal = WorldPosition {
            point: Vec3::new(30., 0., 0.),
            ..player
        };
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.position.player = Some(player);
        state.position.client_time = 100;
        state.position.provenance = MovementProvenance::Server;
        let (mut engine, proxy) = test_engine(Mission::quest(MissionId(1)), state);
        let directory = std::env::temp_dir();
        engine.movement_controller = Some(
            MovementController::new_with_mmaps(
                TerrainSampler::new(&directory).unwrap(),
                &directory,
            )
            .unwrap(),
        );
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 1,
            objective: 0,
            destination: goal,
        });
        engine.queue_world_movement(
            goal,
            1.,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );
        let now = Instant::now();
        engine.observed_vision_pose = Some(ObservedVisionPose {
            player: EntityId(1),
            position: player,
            client_time: 100,
            observed_at: now - Duration::from_millis(700),
            provenance: MovementProvenance::Server,
        });
        let movement = engine.pending_movement.as_mut().unwrap();
        movement.retry.last_progress_at = now - Duration::from_millis(650);
        movement.runtime.route = Some(wow_navigation::Route {
            points: vec![player.point, goal.point],
            cost: 30.,
        });
        let context = engine
            .navigation_vision_context(
                engine.pending_movement.as_ref().unwrap(),
                player,
                LocomotionMode::Ground,
            )
            .unwrap();
        (engine, proxy, player, context, now)
    }

    #[test]
    fn typed_separation_pending_origin_requires_its_own_exact_settled_stop() {
        let (mut engine, _, player, _, now) = fixture();
        engine.state.authoritative.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
        engine.state.authoritative.position.provenance = MovementProvenance::Server;
        engine.state.authoritative.position.moving = true;
        engine.state.authoritative.position.flags = 1;
        engine.observed_vision_pose.as_mut().unwrap().observed_at = now - Duration::from_secs(5);
        engine.arm_owned_stop(
            MovementHandoff::capture(&engine.state, true),
            PlanOrigin::SystemPolicy,
        );
        let origin = engine
            .capture_separation_origin(player)
            .expect("accepted moving pose bound to exact pending stop");
        assert!(engine.resolve_separation_origin(&origin, player).is_none());
        let settle = |engine: &mut LaneEngine| {
            engine.state.authoritative.position.client_time += 1;
            engine.state.authoritative.position.provenance = MovementProvenance::BotPrediction;
            engine.state.authoritative.position.moving = false;
            engine.state.authoritative.position.flags = 0;
            let time = engine.state.authoritative.position.client_time;
            let stop = engine.pending_owned_stop.as_mut().unwrap();
            stop.action = Some(ActionId(12));
            stop.written = Some((time, 0));
            engine.refresh_owned_stop();
            assert!(engine.pending_owned_stop.is_none());
        };
        settle(&mut engine);
        let accepted = engine
            .resolve_separation_origin(&origin, player)
            .expect("same stop settles exact stationary origin");
        assert_eq!(engine.separation_pose_evidence(player), Some(accepted));
        assert!(
            engine
                .resolve_separation_origin(
                    &origin,
                    WorldPosition {
                        orientation: 1.,
                        ..player
                    }
                )
                .is_none()
        );
        engine.state.authoritative.position.client_time += 1;
        assert!(engine.resolve_separation_origin(&origin, player).is_none());
        engine.state.authoritative.position.client_time -= 1;
        engine.state.authoritative.position.provenance = MovementProvenance::Server;
        engine.state.authoritative.position.moving = true;
        engine.state.authoritative.position.flags = 1;
        engine.observe_vision_player_pose(
            player,
            engine.state.authoritative.position.client_time,
            true,
        );
        engine.arm_owned_stop(
            MovementHandoff::capture(&engine.state, true),
            PlanOrigin::SystemPolicy,
        );
        let other = engine
            .capture_separation_origin(player)
            .expect("another pending stop");
        assert_ne!(origin, other);
        settle(&mut engine);
        assert!(engine.resolve_separation_origin(&other, player).is_some());
        assert!(engine.resolve_separation_origin(&origin, player).is_none());
    }

    #[test]
    fn typed_separation_stationary_pose_is_not_a_fresh_vision_sample() {
        let (mut engine, _, player, _, now) = fixture();
        engine.state.authoritative.position.provenance = MovementProvenance::Server;
        engine.state.authoritative.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
        engine.observed_vision_pose.as_mut().unwrap().observed_at = now - Duration::from_secs(5);
        let evidence = engine
            .separation_pose_evidence(player)
            .expect("exact accepted stationary pose");
        assert!(
            engine
                .navigation_vision_context(
                    engine.pending_movement.as_ref().unwrap(),
                    player,
                    LocomotionMode::Ground
                )
                .is_some()
        );
        assert!(
            engine.local_vision.latest().is_none(),
            "matching pose is not a fabricated scan"
        );
        assert_eq!(
            engine.observed_vision_pose.unwrap().observed_at,
            now - Duration::from_secs(5)
        );
        let moved = WorldPosition {
            orientation: 1.,
            ..player
        };
        assert!(engine.separation_pose_evidence(moved).is_none());
        engine.state.authoritative.position.client_time += 1;
        assert!(engine.separation_pose_evidence(player).is_none());
        engine.state.authoritative.position.client_time -= 1;
        engine.state.authoritative.position.moving = true;
        assert!(engine.separation_pose_evidence(player).is_none());
        engine.state.authoritative.position.moving = false;
        engine.state.authoritative.control.mover = Some(EntityId(2));
        assert!(engine.separation_pose_evidence(player).is_none());
        engine.state.authoritative.control.mover = None;
        engine.state.pause.insert(PauseReasons::PLAYER_CONTROL);
        assert!(engine.separation_pose_evidence(player).is_none());
        engine.state.pause.remove(PauseReasons::PLAYER_CONTROL);
        engine.arm_owned_stop(
            MovementHandoff::capture(&engine.state, false),
            PlanOrigin::SystemPolicy,
        );
        assert!(engine.separation_pose_evidence(player).is_none());
        engine.pending_owned_stop = None;
        assert_eq!(engine.separation_pose_evidence(player), Some(evidence));
        engine.state.authoritative.position.provenance = MovementProvenance::BotPrediction;
        engine.observed_vision_pose.as_mut().unwrap().provenance =
            MovementProvenance::BotPrediction;
        assert!(engine.separation_pose_evidence(player).is_none());
        // The existing correlated stop settlement is the only caller that
        // marks a predicted pose as stationary enough for this exception.
        engine.arm_owned_stop(
            MovementHandoff::capture(&engine.state, false),
            PlanOrigin::SystemPolicy,
        );
        assert!(engine.separation_pose_evidence(player).is_none());
        engine.state.authoritative.position.client_time += 1;
        let time = engine.state.authoritative.position.client_time;
        let stop = engine.pending_owned_stop.as_mut().unwrap();
        stop.action = Some(ActionId(9));
        stop.written = Some((time, 0));
        engine.refresh_owned_stop();
        assert!(engine.pending_owned_stop.is_none());
        assert!(engine.separation_pose_evidence(player).is_some());
        engine.state.authoritative.position.provenance = MovementProvenance::PlayerPrediction;
        engine.observed_vision_pose.as_mut().unwrap().provenance =
            MovementProvenance::PlayerPrediction;
        assert!(engine.separation_pose_evidence(player).is_none());
    }

    #[test]
    fn independent_survey_uses_accepted_facing_not_goal_chord() {
        let (mut engine, _, player, _, _) = fixture();
        engine.state.authoritative.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
        engine.state.authoritative.position.provenance = MovementProvenance::Server;
        let player = WorldPosition {
            orientation: -1.1109774,
            ..player
        };
        engine.state.authoritative.position.player = Some(player);
        let time = engine.state.authoritative.position.client_time;
        engine.observe_vision_player_pose(player, time, true);
        let context = |engine: &LaneEngine, position| {
            engine
                .navigation_vision_context(
                    engine.pending_movement.as_ref().unwrap(),
                    position,
                    LocomotionMode::Ground,
                )
                .unwrap()
        };
        let original = context(&engine, player);
        assert!(original.independent);
        assert_eq!(original.facing, player.orientation);
        assert_eq!(
            engine
                .movement_controller
                .as_ref()
                .unwrap()
                .local_vision_context(player, original.goal)
                .unwrap()
                .0,
            0.
        );
        // The measured successful via from the identical physical seam
        // lies in the actor's actual fan (bearing -1.413 rad), not east.
        assert!((-1.413_f32 - original.facing).abs() < std::f32::consts::FRAC_PI_6);
        let now = Instant::now();
        assert!(engine.local_vision.record_test_frame(
            original,
            now,
            now,
            Some(frame(original, now, VisionCell::Clear))
        ));
        engine.movement_controller.as_ref().unwrap().clear_route();
        let after = context(&engine, player);
        assert_eq!(after.facing, original.facing);
        assert!(engine.local_vision.latest_fresh(after, now).is_some());
        let turned = WorldPosition {
            orientation: player.orientation + 0.7,
            ..player
        };
        engine.state.authoritative.position.player = Some(turned);
        engine.state.authoritative.position.client_time += 1;
        engine.observe_vision_player_pose(turned, time + 1, true);
        let actual_turn = context(&engine, turned);
        assert!(
            engine
                .local_vision
                .latest_fresh(actual_turn, Instant::now())
                .is_none()
        );
    }

    #[tokio::test]
    async fn independent_stationary_survey_requires_exact_owned_stop_after_repair() {
        let (mut engine, mut proxy, player, _, now) = fixture();
        engine.state.authoritative.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
        engine.state.authoritative.position.provenance = MovementProvenance::BotPrediction;
        engine.state.authoritative.position.moving = false;
        engine.state.authoritative.position.flags = 0;
        engine.observed_vision_pose.as_mut().unwrap().provenance =
            MovementProvenance::BotPrediction;
        engine.observed_vision_pose.as_mut().unwrap().observed_at = now - Duration::from_secs(5);
        let context = |engine: &LaneEngine| {
            engine.navigation_vision_context(
                engine.pending_movement.as_ref().unwrap(),
                player,
                LocomotionMode::Ground,
            )
        };
        assert!(context(&engine).is_none());
        engine.arm_owned_stop(
            MovementHandoff::capture(&engine.state, false),
            PlanOrigin::SystemPolicy,
        );
        assert!(context(&engine).is_none());
        engine.state.authoritative.position.client_time += 1;
        let time = engine.state.authoritative.position.client_time;
        let stop = engine.pending_owned_stop.as_mut().unwrap();
        stop.action = Some(ActionId(9));
        stop.written = Some((time, 0));
        engine.refresh_owned_stop();
        assert!(engine.pending_owned_stop.is_none());
        engine.observe_vision_player_pose(player, time, false);
        let observed_at = now - Duration::from_secs(5);
        engine.observed_vision_pose.as_mut().unwrap().observed_at = observed_at;
        let settled = context(&engine).expect("exact correlated stationary ordinary survey");
        assert!(settled.stationary.is_some());
        assert_eq!(settled.position_observed_at, observed_at);
        let sampled = Instant::now();
        let mut sample = frame(settled, sampled, VisionCell::Blocked);
        for row in &mut sample.static_clearance {
            row[0..VISION_COLUMNS / 2].fill(wow_navigation::vmap::StaticClearance::Clear);
        }
        let openings = sample.ranked_verified_openings();
        assert!(!openings.is_empty());
        assert!(
            engine
                .local_vision
                .record_test_frame(settled, sampled, sampled, Some(sample))
        );
        engine
            .pending_movement
            .as_mut()
            .unwrap()
            .retry
            .recovery_started = true;
        let movement = engine.pending_movement.as_ref().unwrap();
        assert!(engine.vision_repair_eligible(movement));
        assert!(engine.fresh_vision_route_frame(movement, player).is_some());
        assert_eq!(
            engine.observed_vision_pose.unwrap().observed_at,
            observed_at
        );
        engine.pending_movement.as_mut().unwrap().awaiting_progress = true;
        assert!(
            context(&engine).is_none_or(|survey| survey.stationary.is_none()),
            "an outstanding step cannot authorize a stationary survey"
        );
        engine.pending_movement.as_mut().unwrap().awaiting_progress = false;
        engine.state.authoritative.position.moving = true;
        assert!(
            context(&engine).is_none_or(|survey| survey.stationary.is_none()),
            "moving pose cannot authorize a stationary survey"
        );
        engine.state.authoritative.position.moving = false;
        engine.state.authoritative.position.client_time += 1;
        assert!(context(&engine).is_none());
        engine.state.authoritative.position.client_time -= 1;
        engine.state.pause.insert(PauseReasons::PLAYER_CONTROL);
        assert!(context(&engine).is_none());
        engine.state.pause.remove(PauseReasons::PLAYER_CONTROL);

        // A current stationary survey is advisory, but must not be discarded
        // merely because the owned stop settled. Only plan a checked opening.
        let mut movement = engine.pending_movement.take().unwrap();
        assert!(
            engine
                .repair_vision_route(
                    &mut movement,
                    player,
                    LocomotionMode::Ground,
                    VisionRouteState::Failed,
                    true
                )
                .await
        );
        assert!(matches!(
            movement.route_turn,
            super::super::route_turn::RouteTurn::Obstruction
        ));
        let hint = movement.vision_via.clone().unwrap();
        assert!(openings.contains(&hint.point));
        assert!(movement.runtime.route.is_none());
        assert!(proxy.try_recv().is_err());
        assert_eq!(
            engine.take_vision_via(&mut movement, player),
            Some(hint.point)
        );
        movement.vision_via = Some(hint);
        engine.state.pause.insert(PauseReasons::PLAYER_CONTROL);
        assert!(engine.take_vision_via(&mut movement, player).is_none());
        assert!(proxy.try_recv().is_err());
    }

    fn frame(context: VisionContext, sampled_at: Instant, center: VisionCell) -> LocalVisionFrame {
        let mut cells = [[VisionCell::Clear; VISION_COLUMNS]; VISION_ROWS];
        let mut ground_heights = [[Some(context.origin.point.z); VISION_COLUMNS]; VISION_ROWS];
        for col in [VISION_COLUMNS / 2 - 1, VISION_COLUMNS / 2] {
            cells[0][col] = center;
            ground_heights[0][col] = None;
            for row in 1..VISION_ROWS {
                cells[row][col] = VisionCell::Occluded;
                ground_heights[row][col] = None;
            }
        }
        LocalVisionFrame {
            surface_anchor_z: Some(context.origin.point.z),
            physical_anchor_z: Some(context.origin.point.z),
            origin_support: wow_navigation::detour::VisionOriginSupport::VerifiedContact,
            origin: context.origin,
            facing: context.facing,
            sampled_at,
            assets: None,
            cells,
            ground_heights,
            mesh_heights: ground_heights,
            static_clearance: [[wow_navigation::vmap::StaticClearance::Unknown; VISION_COLUMNS];
                VISION_ROWS],
            center_clearance_yards: 0.,
            left_clearance_yards: VISION_RANGE_YARDS,
            right_clearance_yards: VISION_RANGE_YARDS,
            drop_ahead: center == VisionCell::UnsafeDrop,
        }
    }

    fn record(
        engine: &mut LaneEngine,
        context: VisionContext,
        timestamp: Instant,
        center: VisionCell,
    ) {
        assert!(engine.local_vision.record_test_frame(
            context,
            timestamp,
            timestamp + Duration::from_millis(10),
            Some(frame(context, timestamp, center))
        ));
    }

    #[test]
    fn supplemental_attempt_memo_ignores_clock_but_reopens_changed_heading_or_support() {
        use ground_history::{VisionRepair, VisionRepairMode, VisionRepairSource};
        let (mut engine, _, player, vision, now) = fixture();
        let context = wow_navigation::GroundPreviewContext {
            stamp: engine.state.stamp(),
            character: engine.state.authoritative.session.character_guid.unwrap(),
        };
        let make = |vision, frame: &LocalVisionFrame, blocked| {
            VisionRepair::new(
                context,
                vision,
                frame,
                VisionRepairSource::Synthetic,
                blocked,
                VisionRepairMode::SupplementalOpening,
                None,
            )
        };
        let forward = frame(vision, now, VisionCell::Blocked);
        let blocker = Some(Vec3::new(1., 0., 0.));
        let attempt = make(vision, &forward, blocker);
        assert!(!engine.ground_history.repeated_repair(&attempt));
        engine.ground_history.remember_repair(attempt);
        let mut refreshed = forward.clone();
        refreshed.sampled_at += Duration::from_secs(5);
        assert!(
            engine
                .ground_history
                .repeated_repair(&make(vision, &refreshed, blocker))
        );
        assert!(!engine.ground_history.repeated_repair(&make(
            vision,
            &forward,
            Some(Vec3::new(0., 1., 0.))
        )));
        refreshed.cells[0][VISION_COLUMNS / 2 - 1] = VisionCell::Clear;
        refreshed.static_clearance[0][VISION_COLUMNS / 2 - 1] =
            wow_navigation::vmap::StaticClearance::Clear;
        assert!(
            !engine
                .ground_history
                .repeated_repair(&make(vision, &refreshed, blocker))
        );
        let changed = VisionContext {
            origin: WorldPosition {
                orientation: 1.,
                ..player
            },
            ..vision
        };
        let unchanged_coverage = make(changed, &forward, blocker);
        assert!(engine.ground_history.repeated_repair(&unchanged_coverage));
        let mut rotated = forward.clone();
        rotated.facing = 1.;
        let fresh = make(changed, &rotated, blocker);
        assert!(!engine.ground_history.repeated_repair(&fresh));
        assert!(!fresh.current(
            context,
            player,
            vision.goal,
            vision.semantic_destination,
            vision.acceptable_range
        ));
        let higher = WorldPosition {
            point: Vec3::new(player.point.x, player.point.y, player.point.z + 3.),
            ..player
        };
        assert!(!fresh.current(
            context,
            higher,
            vision.goal,
            vision.semantic_destination,
            vision.acceptable_range
        ));
    }

    #[test]
    fn verified_turns_share_only_completed_exact_evidence() {
        use ground_history::{VisionRepairMode as Mode, VisionRepairSource};
        let (mut engine, _, player, context, now) = fixture();
        let mut sample = frame(context, now, VisionCell::Blocked);
        sample.static_clearance =
            [[wow_navigation::vmap::StaticClearance::Clear; VISION_COLUMNS]; VISION_ROWS];
        let start = wow_navigation::GroundPreviewContext {
            stamp: engine.state.stamp(),
            character: engine.state.authoritative.session.character_guid.unwrap(),
        };
        let blocked = Some(Vec3::new(0.7, 0., 0.));
        let key = |vision, edge, mode, point| {
            ground_history::VisionRepair::new(
                start,
                vision,
                &sample,
                VisionRepairSource::Synthetic,
                edge,
                mode,
                point,
            )
        };
        let first = sample.ranked_verified_openings()[0];
        let other = sample.ranked_verified_openings()[1];
        let attempt = key(context, blocked, Mode::ExactOpening, Some(first));
        assert!(!engine.ground_history.repeated_repair(&attempt));
        engine.ground_history.remember_repair(attempt);
        assert!(engine.ground_history.repeated_repair(&key(
            context,
            blocked,
            Mode::ExactOpening,
            Some(first)
        )));
        assert!(!engine.ground_history.repeated_repair(&key(
            context,
            blocked,
            Mode::ExactOpening,
            Some(other)
        )));
        assert!(!engine.ground_history.repeated_repair(&key(
            context,
            blocked,
            Mode::ShortObstruction,
            None
        )));
        assert!(!engine.ground_history.repeated_repair(&key(
            context,
            None,
            Mode::ExactOpening,
            Some(first)
        )));
        let changed = VisionContext {
            goal: Vec3::new(1., 2., 3.),
            ..context
        };
        assert!(!engine.ground_history.repeated_repair(&key(
            changed,
            blocked,
            Mode::ExactOpening,
            Some(first)
        )));
        let changed = VisionContext {
            origin: WorldPosition {
                point: Vec3::new(player.point.x, player.point.y, player.point.z + 0.1),
                ..player
            },
            ..context
        };
        assert!(!engine.ground_history.repeated_repair(&key(
            changed,
            blocked,
            Mode::ExactOpening,
            Some(first)
        )));
    }

    #[test]
    fn previously_failed_direction_reopens_only_with_new_checked_support() {
        use ground_history::{VisionRepairMode as Mode, VisionRepairSource};
        use wow_navigation::vmap::StaticClearance;
        let (mut engine, _, _, context, now) = fixture();
        let mut first = frame(context, now, VisionCell::Blocked);
        first.static_clearance = [[StaticClearance::Unknown; VISION_COLUMNS]; VISION_ROWS];
        let center = VISION_COLUMNS / 2;
        for row in 0..4 {
            for column in [center + 3, center + 4] {
                first.static_clearance[row][column] = StaticClearance::Clear;
            }
        }
        let opening = first.ranked_verified_openings().first().copied().unwrap();
        let stamp = wow_navigation::GroundPreviewContext {
            stamp: engine.state.stamp(),
            character: engine.state.authoritative.session.character_guid.unwrap(),
        };
        let make = |sample: &LocalVisionFrame, vision| {
            ground_history::VisionRepair::new(
                stamp,
                vision,
                sample,
                VisionRepairSource::Synthetic,
                None,
                Mode::StalledOpening,
                Some(opening),
            )
        };
        engine.ground_history.remember_repair(make(&first, context));
        let mut same = first.clone();
        same.sampled_at += Duration::from_millis(200);
        assert!(engine.ground_history.repeated_repair(&make(&same, context)));
        for column in [center + 3, center + 4] {
            same.static_clearance[4][column] = StaticClearance::Clear;
        }
        assert!(
            !engine.ground_history.repeated_repair(&make(&same, context)),
            "independent adjacent checked continuation is new evidence"
        );
        same.static_clearance[4][center + 4] = StaticClearance::Unknown;
        assert!(
            engine.ground_history.repeated_repair(&make(&same, context)),
            "single ray is not a verified opening"
        );
        let changed_goal = VisionContext {
            goal: Vec3::new(context.goal.x, context.goal.y, context.goal.z + 5.),
            ..context
        };
        assert!(
            !engine
                .ground_history
                .repeated_repair(&make(&first, changed_goal))
        );
    }

    #[tokio::test]
    async fn failed_route_without_exact_obstruction_uses_distinct_verified_opening_then_yields() {
        use ground_history::VisionRepairMode::StalledOpening;
        for exhaust in [false, true] {
            let (mut engine, mut proxy, player, context, now) = fixture();
            let mut movement = engine.pending_movement.take().unwrap();
            let mode = LocomotionMode::Ground;
            let mut sample = frame(
                context,
                now - Duration::from_millis(250),
                VisionCell::Blocked,
            );
            sample.static_clearance =
                [[wow_navigation::vmap::StaticClearance::Clear; VISION_COLUMNS]; VISION_ROWS];
            for age in [500, 250] {
                let time = now - Duration::from_millis(age);
                let mut observed = sample.clone();
                observed.sampled_at = time;
                assert!(engine.local_vision.record_test_frame(
                    context,
                    time,
                    time + Duration::from_millis(10),
                    Some(observed)
                ));
            }
            let preferred = sample.preferred_opening().unwrap();
            let verified = sample.ranked_verified_openings();
            let key = engine
                .repair_key(context, &sample, None, StalledOpening, Some(preferred))
                .unwrap();
            engine.ground_history.remember_repair(key);
            let distinct = engine.new_opening(context, None, &sample, false).unwrap().0;
            assert_ne!(preferred, distinct);
            assert!(verified.contains(&distinct));
            assert_eq!(
                engine.new_opening(context, None, &sample, true).unwrap().0,
                verified[0],
                "opening history without an exact obstruction cannot consume the exact-obstruction mode"
            );
            if exhaust {
                for point in verified {
                    let key = engine
                        .repair_key(context, &sample, None, StalledOpening, Some(point))
                        .unwrap();
                    engine.ground_history.remember_repair(key);
                }
                assert!(engine.new_opening(context, None, &sample, false).is_none());
                assert!(
                    !engine
                        .try_vision_route_repair(
                            &mut movement,
                            player,
                            mode,
                            VisionRouteState::Failed
                        )
                        .await
                );
                assert!(
                    !engine
                        .wait_for_vision_confirmation(&mut movement, player, mode)
                        .await
                );
                assert!(movement.runtime.route.is_some());
            } else {
                assert!(
                    engine
                        .try_vision_route_repair(
                            &mut movement,
                            player,
                            mode,
                            VisionRouteState::Failed
                        )
                        .await
                );
                assert_eq!(movement.vision_via.as_ref().unwrap().point, distinct);
                assert!(movement.runtime.route.is_none());
            }
            assert!(proxy.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn elapsed_operation_time_does_not_block_evidence_checked_repair() {
        let (mut engine, mut proxy, player, context, now) = fixture();
        let mut movement = engine.pending_movement.take().unwrap();
        for age in [500, 250] {
            record(
                &mut engine,
                context,
                now - Duration::from_millis(age),
                VisionCell::Blocked,
            );
        }
        movement.retry.started_at = now - Duration::from_secs(600);
        let mode = LocomotionMode::Ground;
        assert!(
            engine
                .try_vision_route_repair(&mut movement, player, mode, VisionRouteState::Failed)
                .await
        );
        assert!(
            !engine
                .wait_for_vision_confirmation(&mut movement, player, mode)
                .await
        );
        assert!(movement.runtime.route.is_none());
        assert!(proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn vision_repair_uses_geometry_instead_of_time_or_movement_id() {
        for different_turn in [false, true] {
            let (mut engine, mut proxy, player, context, now) = fixture();
            let mut movement = engine.pending_movement.take().unwrap();
            let deadline = movement.retry.started_at + movement.retry.operation_budget;
            let mode = LocomotionMode::Ground;
            for age in [620, 420] {
                record(
                    &mut engine,
                    context,
                    now - Duration::from_millis(age),
                    VisionCell::Blocked,
                );
            }
            let route = movement.runtime.route.clone();
            assert!(
                engine
                    .try_vision_route_repair(&mut movement, player, mode, VisionRouteState::Failed)
                    .await
            );
            let first = movement.vision_via.take().unwrap().point;
            let attempt = movement.vision_repair.take().unwrap();
            assert!(!engine.ground_history.repeated_repair(&attempt.key));
            engine.ground_history.remember_repair(attempt.key);
            assert!(
                !engine
                    .wait_for_vision_confirmation(&mut movement, player, mode)
                    .await
            );
            movement.runtime.route = route;
            if !different_turn {
                movement.runtime.id = MovementId(movement.runtime.id.0 + 1);
            }
            let next = engine
                .navigation_vision_context(&movement, player, mode)
                .unwrap();
            for age in [220, 20] {
                let time = now - Duration::from_millis(age);
                let mut sample = frame(next, time, VisionCell::Blocked);
                if different_turn {
                    // Keep only the opposite opening.
                    for row in &mut sample.cells {
                        row[VISION_COLUMNS / 2 + 1..].fill(VisionCell::Occluded);
                    }
                }
                assert!(engine.local_vision.record_test_frame(
                    next,
                    time,
                    time + Duration::from_millis(10),
                    Some(sample)
                ));
            }
            assert_eq!(
                engine
                    .try_vision_route_repair(&mut movement, player, mode, VisionRouteState::Failed)
                    .await,
                different_turn
            );
            if different_turn {
                assert!(movement.vision_via.as_ref().unwrap().point.y * first.y < 0.);
            } else {
                assert!(movement.runtime.route.is_some());
                assert!(
                    !engine
                        .wait_for_vision_confirmation(&mut movement, player, mode)
                        .await
                );
            }
            assert_eq!(
                movement.retry.started_at + movement.retry.operation_budget,
                deadline
            );
            assert!(proxy.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn confirmed_vision_obstruction_requests_checked_alternate_route_without_moving_directly()
    {
        let (mut engine, mut proxy, player, context, now) = fixture();
        let mut movement = engine.pending_movement.take().unwrap();
        let original_goal = movement.destination;
        let original_budget = movement.retry.operation_budget;
        record(
            &mut engine,
            context,
            now - Duration::from_millis(500),
            VisionCell::Blocked,
        );
        assert!(
            !engine
                .try_vision_route_repair(
                    &mut movement,
                    player,
                    LocomotionMode::Ground,
                    VisionRouteState::Failed
                )
                .await
        );
        record(
            &mut engine,
            context,
            now - Duration::from_millis(250),
            VisionCell::Blocked,
        );
        assert!(
            !engine
                .try_vision_route_repair(
                    &mut movement,
                    player,
                    LocomotionMode::Ground,
                    VisionRouteState::Progressing
                )
                .await
        );
        assert!(
            movement.runtime.route.is_some(),
            "an advancing route is not discarded by vision"
        );
        assert!(
            engine
                .try_vision_route_repair(
                    &mut movement,
                    player,
                    LocomotionMode::Ground,
                    VisionRouteState::Failed
                )
                .await
        );
        assert!(movement.runtime.route.is_none());
        assert_eq!(movement.destination, original_goal);
        assert_eq!(movement.retry.operation_budget, original_budget);
        let via = movement
            .vision_via
            .as_ref()
            .expect("known side opening is a planner hint");
        assert!(via.point.y.abs() >= 1.0);
        let authority = engine.vision_via_authority(&movement).unwrap();
        assert!(
            via.fresh_point(player, original_goal.point, authority, Instant::now())
                .is_some()
        );
        assert!(
            via.fresh_point(
                WorldPosition { map: 1, ..player },
                original_goal.point,
                authority,
                Instant::now()
            )
            .is_none()
        );
        assert!(
            via.fresh_point(player, Vec3::new(40., 0., 0.), authority, Instant::now())
                .is_none()
        );
        assert!(
            !engine
                .try_vision_route_repair(
                    &mut movement,
                    player,
                    LocomotionMode::Ground,
                    VisionRouteState::Failed
                )
                .await,
            "a consumed frame cannot authorize another repair"
        );
        assert!(
            proxy.try_recv().is_err(),
            "vision must not issue a direct movement command"
        );
        engine.pending_movement = Some(movement);
        assert!(engine.tick_movement().await);
        assert!(
            engine.route_job.is_some(),
            "normal grounded planning receives the hint"
        );
        assert!(
            engine
                .pending_movement
                .as_ref()
                .unwrap()
                .vision_via
                .is_none(),
            "one-shot route hint is consumed at admission"
        );
        assert!(proxy.try_recv().is_err());
        engine.cancel_route_job();
    }

    #[tokio::test]
    async fn unknown_geometry_and_mismatched_pose_cannot_force_a_repair() {
        let (mut engine, mut proxy, player, context, now) = fixture();
        let mut movement = engine.pending_movement.take().unwrap();
        record(
            &mut engine,
            context,
            now - Duration::from_millis(500),
            VisionCell::Blocked,
        );
        record(
            &mut engine,
            context,
            now - Duration::from_millis(250),
            VisionCell::Unknown,
        );
        assert!(
            !engine
                .try_vision_route_repair(
                    &mut movement,
                    player,
                    LocomotionMode::Ground,
                    VisionRouteState::Failed
                )
                .await
        );
        assert!(
            !engine
                .wait_for_vision_confirmation(&mut movement, player, LocomotionMode::Ground)
                .await
        );
        movement.retry.vision_blocked_since = Some(Instant::now() - Duration::from_secs(60));
        assert!(
            !engine
                .wait_for_vision_confirmation(&mut movement, player, LocomotionMode::Ground)
                .await
        );
        engine.state.authoritative.position.client_time += 1;
        assert!(
            engine
                .navigation_vision_context(&movement, player, LocomotionMode::Ground)
                .is_none()
        );
        assert!(movement.runtime.route.is_some());
        assert!(proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn blocked_step_uses_one_current_verified_side_without_an_edge_witness() {
        use wow_navigation::vmap::StaticClearance;
        for (verified, after_progress, blocked) in [
            (true, true, true),
            (false, true, true),
            (true, false, true),
            (true, true, false),
        ] {
            let (mut engine, mut proxy, player, context, now) = fixture();
            let mut movement = engine.pending_movement.take().unwrap();
            let at = now - Duration::from_millis(250);
            if !after_progress {
                movement.retry.last_progress_at = now;
            }
            let mut sample = frame(context, at, VisionCell::Blocked);
            if verified {
                for row in &mut sample.static_clearance {
                    row[0..VISION_COLUMNS / 2].fill(StaticClearance::Clear);
                }
            }
            let sides = sample.ranked_verified_openings();
            assert_eq!(!sides.is_empty(), verified);
            assert!(engine.local_vision.record_test_frame(
                context,
                at,
                at + Duration::from_millis(10),
                Some(sample)
            ));
            let repaired = engine
                .repair_vision_route(
                    &mut movement,
                    player,
                    LocomotionMode::Ground,
                    VisionRouteState::Failed,
                    blocked,
                )
                .await;
            assert_eq!(repaired, verified && after_progress && blocked);
            if repaired {
                assert!(sides.contains(&movement.vision_via.as_ref().unwrap().point));
                assert!(movement.runtime.route.is_none());
            } else {
                assert!(movement.runtime.route.is_some());
            }
            assert!(proxy.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn a_blocked_step_stops_owned_forward_motion_once_during_confirmation() {
        let (mut engine, mut proxy, player, context, now) = fixture();
        record(
            &mut engine,
            context,
            now - Duration::from_millis(250),
            VisionCell::Blocked,
        );
        let mut movement = engine.pending_movement.take().unwrap();
        movement.awaiting_progress = true;
        engine.state.authoritative.position.moving = true;
        assert!(
            !engine
                .wait_for_vision_confirmation(&mut movement, player, LocomotionMode::Ground)
                .await
        );
        assert!(
            matches!(proxy.try_recv().unwrap(), WorkerToProxy::Action(action) if action.command() == &GameplayCommand::StopMovement)
        );
        assert!(!movement.awaiting_progress);
        assert!(
            !engine
                .wait_for_vision_confirmation(&mut movement, player, LocomotionMode::Ground)
                .await
        );
        assert!(
            proxy.try_recv().is_err(),
            "deferral must not spam stop or issue movement"
        );
    }

    #[tokio::test]
    async fn hard_block_stops_owned_motion_even_when_advisory_vision_is_unavailable() {
        for repair_attempted in [false, true] {
            let (mut engine, mut proxy, player, _, _) = fixture();
            let mut movement = engine.pending_movement.take().unwrap();
            movement.awaiting_progress = true;
            engine.state.authoritative.position.moving = true;
            if repair_attempted {
                movement.retry.recovery_started = true;
            } else {
                engine.observed_vision_pose = None;
            }
            assert!(
                !engine
                    .wait_for_vision_confirmation(&mut movement, player, LocomotionMode::Ground)
                    .await
            );
            assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
                if action.command() == &GameplayCommand::StopMovement));
            assert!(!movement.awaiting_progress);
            assert!(
                !engine
                    .wait_for_vision_confirmation(&mut movement, player, LocomotionMode::Ground)
                    .await
            );
            assert!(proxy.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn all_hard_local_geometry_rejections_stop_once_without_vision_confirmation() {
        use wow_navigation::NavigationError::*;
        for error in [
            LocalGeometryBlocked,
            LocalGeometryUnknown,
            LocalGeometryStale,
            LocalGeometryUnavailable,
            FloorDiscontinuity,
        ] {
            let (mut engine, mut proxy, _, _, _) = fixture();
            let mut movement = engine.pending_movement.take().unwrap();
            movement.awaiting_progress = true;
            engine.state.authoritative.position.moving = true;
            engine.observed_vision_pose = None;
            assert!(
                engine
                    .stop_after_geometry_rejection(&mut movement, LocomotionMode::Ground, &error)
                    .await
                    .is_some()
            );
            assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
                if action.command() == &GameplayCommand::StopMovement));
            assert!(!movement.awaiting_progress);
            assert!(
                engine
                    .stop_after_geometry_rejection(&mut movement, LocomotionMode::Ground, &error)
                    .await
                    .is_some()
            );
            assert!(proxy.try_recv().is_err());
        }
        let (mut engine, mut proxy, _, _, _) = fixture();
        let mut movement = engine.pending_movement.take().unwrap();
        movement.awaiting_progress = true;
        assert!(
            engine
                .stop_after_geometry_rejection(
                    &mut movement,
                    LocomotionMode::Ground,
                    &RoutePlannerBusy
                )
                .await
                .is_none()
        );
        assert!(
            engine
                .stop_after_geometry_rejection(
                    &mut movement,
                    LocomotionMode::Flight,
                    &LocalGeometryUnknown
                )
                .await
                .is_none()
        );
        assert!(proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn hard_block_never_stops_motion_without_current_control_authority() {
        for fence in ["manual", "epoch", "transfer"] {
            let (mut engine, mut proxy, player, _, _) = fixture();
            let mut movement = engine.pending_movement.take().unwrap();
            movement.awaiting_progress = true;
            engine.state.authoritative.position.moving = true;
            match fence {
                "manual" => engine
                    .state
                    .pause
                    .insert(wow_domain::PauseReasons::PLAYER_CONTROL),
                "epoch" => engine.state.movement_epoch = engine.state.movement_epoch.next(),
                "transfer" => engine.world_transfer_held = true,
                _ => unreachable!(),
            }
            assert!(
                !engine
                    .wait_for_vision_confirmation(&mut movement, player, LocomotionMode::Ground)
                    .await
            );
            assert!(proxy.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn ordinary_route_yields_only_to_its_first_exact_survey() {
        let (mut engine, mut proxy, player, _, _) = fixture();
        engine.state.authoritative.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
        engine.state.authoritative.quests.journal_authoritative = true;
        engine
            .state
            .authoritative
            .quests
            .active
            .insert(1, Default::default());
        engine.pending_movement.as_mut().unwrap().runtime.route = None;
        let movement = engine.pending_movement.as_ref().unwrap();
        let context = engine
            .navigation_vision_context(movement, player, LocomotionMode::Ground)
            .unwrap();
        assert!(context.independent);
        assert!(
            !engine.defer_route_for_initial_survey(movement, player),
            "no scan is not a reason to wait"
        );
        let release = engine
            .local_vision
            .hold_test_sample(context, Instant::now());
        assert!(Box::pin(engine.tick_movement()).await);
        assert!(engine.pending_movement.is_some(), "keep the same objective");
        assert!(
            engine.route_job.is_none(),
            "do not spend a route slot or change the survey pose"
        );
        assert!(
            proxy.try_recv().is_err(),
            "no stop, turn, or unchecked step"
        );
        release.send(()).unwrap();
        while !engine.local_vision.test_sample_finished() {
            tokio::task::yield_now().await;
        }
        assert!(Box::pin(engine.tick_movement()).await);
        assert!(
            engine.route_job.is_some(),
            "explicit unavailable sample admits the checked planner"
        );
        assert!(
            proxy.try_recv().is_err(),
            "planner admission is not movement clearance"
        );
    }

    #[tokio::test]
    #[ignore = "requires WOW_TEST_DATA terrain, MMAP and VMAP"]
    async fn abbey_wall_first_route_reads_the_completed_real_survey() {
        use wow_infra::logging::structured::diagnostic_path;
        // Captured Mage approach. Model the exact origin as an accepted
        // observation; this replay does not assert a server collision.
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let player = WorldPosition {
            map: 0,
            point: Vec3::new(-8917.705, -141.16446, 80.78252),
            orientation: 0.679023,
        };
        let destination = WorldPosition {
            point: Vec3::new(-8903.498, -160.82399, 82.18176),
            ..player
        };
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
        state.position.player = Some(player);
        state.position.provenance = MovementProvenance::Server;
        state.position.client_time = 100;
        state.quests.journal_authoritative = true;
        state.quests.active.insert(783, Default::default());
        let (mut engine, mut out) = test_engine(Mission::quest(MissionId(1)), state);
        engine.movement_controller = Some(
            MovementController::new_with_mmaps_and_vmaps(
                TerrainSampler::new(root.join("maps")).unwrap(),
                root.join("mmaps"),
                root.join("vmaps"),
            )
            .unwrap(),
        );
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 783,
            objective: 0,
            destination,
        });
        engine.queue_world_movement(
            destination,
            5.,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::ApproachGroundedTarget,
        );
        engine.observe_vision_player_pose(player, 100, true);
        let dir =
            std::env::temp_dir().join(format!("wow-abbey-first-survey-{}", std::process::id()));
        let stream = DiagnosticStream::Navigation;
        let path = diagnostic_path(&dir, stream, engine.state.lane);
        let logger = DiagnosticLogger::new(
            "abbey-first-survey",
            [(stream, engine.state.lane, path.clone())],
        );
        engine.diagnostics = Some(logger.clone());
        assert!(Box::pin(engine.tick_movement()).await);
        assert!(engine.route_job.is_none(), "defer only the unproved route");
        assert!(
            out.try_recv().is_err(),
            "the pending scan did not issue movement"
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            while !engine.local_vision.test_sample_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("offline geometry survey completes");
        assert!(Box::pin(engine.tick_movement()).await);
        let job = engine.route_job.take().expect("checked route job admitted");
        // Verify consumption in the blocking worker, not merely the input
        // handed to it. Cancel after it has read and checked the survey.
        let observed = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                logger.flush();
                let trace = std::fs::read_to_string(&path).unwrap();
                if trace.contains("movement_route_survey_consumed") {
                    break trace;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        job.cancellation.cancel();
        let trace = observed.expect("ordinary worker consumes the current survey");
        let consumed = trace
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .find(|record| record["record_type"] == "movement_route_survey_consumed")
            .unwrap();
        assert_eq!(consumed["frame_origin"], serde_json::json!(player));
        assert_eq!(
            consumed["frame_facing"],
            serde_json::json!(player.orientation)
        );
        assert_eq!(
            consumed["destination"],
            serde_json::json!(destination.point)
        );
        assert!(
            out.try_recv().is_err(),
            "advisory frame alone did not issue movement"
        );
        assert!(trace.contains("initial_exact_survey_pending"));
        let request = trace
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .find(|record| record["record_type"] == "movement_route_requested")
            .expect("ordinary route requested");
        assert_eq!(request["vision_frame_available"], true);
        assert_eq!(request["vision_frame_reason"], "available");
        drop(engine);
        drop(logger);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ordinary_admission_uses_fresh_frame_without_consuming_a_repair() {
        let (mut engine, _, player, context, now) = fixture();
        record(
            &mut engine,
            context,
            now - Duration::from_millis(250),
            VisionCell::Blocked,
        );
        let movement = engine.pending_movement.as_ref().unwrap();
        let (frame, facing) = engine.fresh_vision_route_frame(movement, player).unwrap();
        assert!(frame.geometry_scope_matches(Instant::now(), player, facing));
        assert!(!frame.ranked_openings().is_empty());
        assert!(!movement.retry.recovery_started);
        assert!(movement.runtime.route.is_some());
        engine.local_vision.clear();
        assert!(
            engine
                .fresh_vision_route_frame(engine.pending_movement.as_ref().unwrap(), player)
                .is_none()
        );
    }

    #[tokio::test]
    async fn first_accepted_player_clock_reset_updates_vision_without_replay_refresh() {
        let (mut engine, _, player, _, _) = fixture();
        engine.state.authoritative.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
        engine.state.authoritative.quests.journal_authoritative = true;
        engine
            .state
            .authoritative
            .quests
            .active
            .insert(1, Default::default());
        engine.pending_movement.as_mut().unwrap().runtime.route = None;
        engine.last_local_movement = None;
        let position = WorldPosition {
            point: Vec3::new(0.25, 0., 0.),
            ..player
        };
        let client_time = 99;
        let prediction = LocalMovementPrediction {
            source: MovementProvenance::PlayerPrediction,
            owner: engine.state.ownership,
            epoch: engine.state.movement_epoch,
            mover: EntityId(1),
            client_time,
            observation: ProtocolObservation::PlayerPosition {
                position,
                moving: false,
                flags: 0,
                client_time,
            },
        };
        assert!(
            Box::pin(engine.handle(LaneMessage::Observation(
                ProtocolObservation::MovementPrediction(Box::new(prediction))
            )))
            .await
        );
        assert_eq!(engine.state.authoritative.position.player, Some(position));
        assert_eq!(
            engine.state.authoritative.position.provenance,
            MovementProvenance::PlayerPrediction
        );
        assert_eq!(engine.state.authoritative.position.client_time, client_time);
        let observed = engine.observed_vision_pose.unwrap();
        assert_eq!(observed.client_time, client_time);
        assert_eq!(observed.position, position);
        assert_eq!(observed.provenance, MovementProvenance::PlayerPrediction);
        assert_eq!(
            engine.fresh_navigation_player_provenance(position),
            Some(MovementProvenance::PlayerPrediction)
        );
        for replay_time in [client_time, client_time - 1] {
            let replay = LocalMovementPrediction {
                source: MovementProvenance::PlayerPrediction,
                owner: engine.state.ownership,
                epoch: engine.state.movement_epoch,
                mover: EntityId(1),
                client_time: replay_time,
                observation: ProtocolObservation::PlayerPosition {
                    position: WorldPosition {
                        point: Vec3::new(1., 0., 0.),
                        ..position
                    },
                    moving: false,
                    flags: 0,
                    client_time: replay_time,
                },
            };
            assert!(
                Box::pin(engine.handle(LaneMessage::Observation(
                    ProtocolObservation::MovementPrediction(Box::new(replay))
                )))
                .await
            );
            assert_eq!(engine.state.authoritative.position.player, Some(position));
            assert_eq!(
                engine.observed_vision_pose.unwrap().observed_at,
                observed.observed_at
            );
            assert_eq!(
                engine.observed_vision_pose.unwrap().client_time,
                client_time
            );
        }
    }

    #[test]
    fn control_change_retains_only_exact_stationary_physical_pose() {
        for source in [
            MovementProvenance::Server,
            MovementProvenance::PlayerPrediction,
        ] {
            let (mut engine, _, player, _, _) = fixture();
            engine.state.authoritative.position.provenance = source;
            engine.observed_vision_pose.as_mut().unwrap().provenance = source;
            let before = engine.observed_vision_pose.unwrap();
            engine.retain_stationary_navigation_pose_on_control_change();
            let after = engine.observed_vision_pose.unwrap();
            assert_eq!(after.position, player);
            assert_eq!(after.client_time, before.client_time);
            assert_eq!(
                after.observed_at, before.observed_at,
                "no fabricated fresh observation"
            );
            assert_eq!(after.provenance, source);
        }
        for invalid in [
            "missing",
            "clock",
            "map",
            "heading",
            "mover",
            "transport",
            "moving",
            "flags",
            "transfer",
            "waiting_entry",
            "outside_world",
            "source_mismatch",
            "bot_prediction",
            "proxy_prediction",
            "unknown",
        ] {
            let (mut engine, _, player, _, _) = fixture();
            match invalid {
                "missing" => engine.observed_vision_pose = None,
                "clock" => engine.state.authoritative.position.client_time += 1,
                "map" => {
                    engine.state.authoritative.position.player = Some(WorldPosition {
                        map: player.map + 1,
                        ..player
                    })
                }
                "heading" => {
                    engine.state.authoritative.position.player = Some(WorldPosition {
                        orientation: 1.,
                        ..player
                    })
                }
                "mover" => engine.state.authoritative.control.mover = Some(EntityId(2)),
                "transport" => engine.state.authoritative.transport.attached = Some(true),
                "moving" => engine.state.authoritative.position.moving = true,
                "flags" => engine.state.authoritative.position.flags = 1,
                "transfer" => engine.world_transfer_held = true,
                "waiting_entry" => engine.state.authoritative.session.awaiting_world_entry = true,
                "outside_world" => engine.state.authoritative.session.in_world = false,
                "source_mismatch" => {
                    engine.state.authoritative.position.provenance =
                        MovementProvenance::PlayerPrediction
                }
                "bot_prediction" | "proxy_prediction" | "unknown" => {
                    let source = match invalid {
                        "bot_prediction" => MovementProvenance::BotPrediction,
                        "proxy_prediction" => MovementProvenance::ProxyPrediction,
                        _ => MovementProvenance::Unknown,
                    };
                    engine.state.authoritative.position.provenance = source;
                    engine.observed_vision_pose.as_mut().unwrap().provenance = source;
                }
                _ => unreachable!(),
            }
            engine.retain_stationary_navigation_pose_on_control_change();
            assert!(
                engine.observed_vision_pose.is_none(),
                "invalid retained pose: {invalid}"
            );
        }
    }

    #[test]
    fn pose_provenance_distinguishes_predictions_from_server_echoes() {
        let (mut engine, _, player, _, _) = fixture();
        engine.state.authoritative.position.client_time = 101;
        engine.state.authoritative.position.provenance = MovementProvenance::BotPrediction;
        engine.observe_vision_player_pose(player, 101, false);
        assert_eq!(
            engine.observed_vision_pose.unwrap().provenance,
            MovementProvenance::BotPrediction
        );
        engine.observe_vision_player_pose(player, 101, true);
        assert_eq!(
            engine.observed_vision_pose.unwrap().provenance,
            MovementProvenance::Server
        );
        let echo_at = engine.observed_vision_pose.unwrap().observed_at;
        engine.observe_vision_player_pose(player, 101, true);
        assert_eq!(engine.observed_vision_pose.unwrap().observed_at, echo_at);
    }

    #[test]
    fn replayed_pose_does_not_refresh_navigation_vision() {
        let (mut engine, _, player, _, _) = fixture();
        let original = engine.observed_vision_pose.unwrap();
        let replay = WorldPosition {
            point: Vec3::new(8., 0., 0.),
            ..player
        };
        engine.observe_vision_player_pose(replay, 99, false);
        assert_eq!(
            engine.observed_vision_pose.unwrap().observed_at,
            original.observed_at
        );
        // The reducer may store a replay; the separately tracked accepted pose
        // must refuse that mismatch rather than making stale geometry actionable.
        engine.state.authoritative.position.player = Some(replay);
        engine.state.authoritative.position.client_time = 99;
        assert!(
            engine
                .navigation_vision_context(
                    engine.pending_movement.as_ref().unwrap(),
                    replay,
                    LocomotionMode::Ground
                )
                .is_none()
        );
    }
    #[test]
    fn observed_quest_giver_classifier_requires_exact_live_npc_and_quest_work_not_travel_spell() {
        let (mut engine, _out, player, _context, _now) = fixture();
        let giver = EntityId(99);
        let position = WorldPosition {
            point: Vec3::new(25., 0., 2.),
            ..player
        };
        engine.state.authoritative.session.world_entry_revision = Some(StateRevision(1));
        engine.state.authoritative.entities.0.insert(
            giver,
            wow_state::entities::EntityState {
                id: giver,
                entry: 197,
                kind: wow_state::entities::EntityKind::Unit,
                interactable: true,
                position: Some(position),
                ..Default::default()
            },
        );
        let movement = engine.pending_movement.as_mut().unwrap();
        movement.work.key = QuestWorkKey::TurnIn { quest: 783 };
        movement.purpose = MovementPurpose::ApproachGroundedTarget;
        movement.resume_origin = PlanOrigin::SystemPolicy;
        movement.resume = Some(GameplayCommand::TurnInQuest { quest: 783, giver });
        movement.travel_preparation_done = true;
        let movement = engine.pending_movement.as_ref().unwrap();
        let target = engine
            .quest_giver_environment_target(movement, player)
            .unwrap();
        assert_eq!(target.position, position);
        assert_eq!(target.entry, 197);
        assert_eq!(target.quest, Some(783));
        assert!(engine.state.authoritative.capabilities.spells.is_empty());
        let mut changed = movement.clone();
        changed.resume = Some(GameplayCommand::QueryQuestGivers);
        assert!(
            engine
                .quest_giver_environment_target(&changed, player)
                .is_none()
        );
        changed.resume = Some(GameplayCommand::Interact(giver));
        assert!(
            engine
                .quest_giver_environment_target(&changed, player)
                .is_none()
        );
        engine
            .state
            .authoritative
            .quests
            .giver_status
            .insert(giver, 6);
        assert!(
            engine
                .quest_giver_environment_target(&changed, player)
                .is_some()
        );
        changed.resume_origin = PlanOrigin::Operator;
        assert!(
            engine
                .quest_giver_environment_target(&changed, player)
                .is_none()
        );
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&giver)
            .unwrap()
            .position = Some(WorldPosition {
            map: player.map + 1,
            ..position
        });
        assert!(
            engine
                .quest_giver_environment_target(engine.pending_movement.as_ref().unwrap(), player)
                .is_none()
        );
        engine.state.authoritative.entities.0.remove(&giver);
        assert!(
            engine
                .quest_giver_environment_target(engine.pending_movement.as_ref().unwrap(), player)
                .is_none()
        );
    }
}
