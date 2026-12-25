//! One versioned local static advisory, not a general entrance registry.
//! Evidence: exact checked capture2 fixture, 5+3+23 Clear steps, no server
//! traversal or long exterior approach proof. All execution still uses the
//! ordinary route planner, authority, safety and checked movement executor.
use super::{
    DispatchOutcome, LaneEngine, MovementHandoff, MovementStopDisposition, PendingMovement,
    ShortRecoveryDispatch,
    local_vision::{GiverEnvironmentTarget, VisionOwner},
};
use std::time::{Duration, Instant};
use wow_domain::ActivationStage;
use wow_domain::{ActionId, EntityId, StateRevision, ValidityStamp, Vec3, WorldPosition};
use wow_infra::world_knowledge::generate::{HashedFileEvidence, verify_hashed_files};
use wow_navigation::{
    LocomotionMode, MovementController, NavigationError,
    detour::SurfaceIdentity,
    environment::{EnvironmentSource, LocalEnvironment},
};
use wow_state::position::MovementProvenance;

const VERSION: u32 = 1;
const NPC: Vec3 = Vec3::new(-8902.59, -162.606, 82.0223);
const CAPTURE_START: Vec3 = Vec3::new(-8910.836, -140.79987, 82.43909);
const EXTERIOR: Vec3 = Vec3::new(-8909.94, -143.62091, 81.95021);
const INTERIOR: Vec3 = Vec3::new(-8910.559, -144.88889, 81.94983);
const LOCAL_RADIUS: f32 = 12.;
pub(super) const CONTACT_RANGE: f32 = 0.1;
const LEASE: Duration = Duration::from_secs(12);

// Exact deployed files from the successful local fixture. Other current
// models remain subject to ordinary per-step body/ground checks. This is not
// an atomic fingerprint of the whole map or a server/dynamic collision claim.
#[derive(Debug)]
pub(super) struct AbbeyAssetProof(Vec<HashedFileEvidence>);
impl AbbeyAssetProof {
    pub(super) fn verify(controller: &MovementController) -> Option<Self> {
        let roots = controller.static_asset_roots()?;
        let files: [&[(&str, &str)]; 3] = [
            &[(
                "0004832.map",
                "0f585d989ac0a496671b2a910084f1b6a6e19249bb4bfa461ecc64747ea6d5b8",
            )],
            &[
                (
                    "000.mmap",
                    "5bfae4cd801172511a7cb76fe64fed4df7814afa4bf97c6e3d214e2da1152609",
                ),
                (
                    "0004832.mmtile",
                    "a11f07356bdc4c198d476e262730da792775c10b9b953269c78f8daf018c2ed7",
                ),
            ],
            &[
                (
                    "000.vmtree",
                    "6cbd069cb3c676c8a53879263cd33faf9ff86c9cbf803ccb5f8c0bc23f811b7d",
                ),
                (
                    "000_32_48.vmtile",
                    "a392163e4a6a2915c047da5601485511afd7439b01e874cc871ea809daf20ca6",
                ),
                (
                    "Nsabbey.wmo.vmo",
                    "ba897c9b1e4656ea998909d24a5b66251774ab7a7ddda63c242fb563c8247df0",
                ),
            ],
        ];
        roots
            .into_iter()
            .zip(files)
            .map(|(root, names)| {
                let hashes = names
                    .iter()
                    .map(|(name, hash)| ((*name).to_owned(), (*hash).to_owned()))
                    .collect();
                verify_hashed_files(root, &hashes)
            })
            .collect::<Option<Vec<_>>>()
            .map(Self)
    }
    fn current(&self) -> bool {
        self.0.len() == 3 && self.0.iter().all(HashedFileEvidence::current)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum IngressPhase {
    Exterior,
    Interior,
}
impl IngressPhase {
    fn target(self) -> Vec3 {
        match self {
            Self::Exterior => EXTERIOR,
            Self::Interior => INTERIOR,
        }
    }
    fn surface(self) -> SurfaceIdentity {
        SurfaceIdentity {
            map_id: 0,
            tile: [12, 13, 0],
            polygon: match self {
                Self::Exterior => 1983,
                Self::Interior => 1984,
            },
        }
    }
    fn environment(self) -> LocalEnvironment {
        match self {
            Self::Exterior => LocalEnvironment::Outdoor,
            Self::Interior => LocalEnvironment::Indoor,
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub(super) struct AbbeyIngress {
    phase: IngressPhase,
    giver: GiverEnvironmentTarget,
    owner: VisionOwner,
    started: Instant,
    last_pose: WorldPosition,
    sent: Option<ShortRecoveryDispatch>,
    stop: Option<IngressStop>,
    crossed_portal: bool,
}
#[derive(Clone, Copy, Debug)]
struct IngressStop {
    handoff: MovementHandoff,
    action: ActionId,
    transport: Option<bool>,
}
impl IngressStop {
    fn transport_result(&mut self, action: ActionId, accepted: bool) {
        if self.action == action {
            self.transport = Some(self.transport.unwrap_or(true) && accepted);
        }
    }
    fn settled(self, state: &super::LaneState) -> bool {
        self.transport == Some(true)
            && self.handoff.context_matches(state)
            && self
                .handoff
                .operationally_stationary(&state.authoritative.position)
    }
}
impl AbbeyIngress {
    pub(super) fn target(self) -> Vec3 {
        self.phase.target()
    }
    pub(super) fn record_step(&mut self, sent: ShortRecoveryDispatch) {
        self.sent = Some(sent);
    }
    pub(super) fn transport_result(&mut self, action: ActionId, accepted: bool) {
        if let Some(sent) = self.sent.as_mut() {
            sent.transport_result(action, accepted);
        }
        if let Some(stop) = self.stop.as_mut() {
            stop.transport_result(action, accepted);
        }
    }
    pub(super) fn note_server_position(&mut self, pose: WorldPosition, revision: StateRevision) {
        if let Some(sent) = self.sent.as_mut()
            && revision > sent.stamp.state
            && (pose.map != self.last_pose.map || pose.point != sent.requested)
        {
            sent.server_conflict = true;
        }
    }
    fn update_pose(
        &mut self,
        pose: WorldPosition,
        provenance: MovementProvenance,
        revision: Option<StateRevision>,
        stamp: ValidityStamp,
        mover: Option<EntityId>,
    ) -> StepProgress {
        if pose.map != self.last_pose.map {
            return StepProgress::Failed;
        }
        let Some(sent) = self.sent else {
            return if pose.point == self.last_pose.point {
                StepProgress::Settled
            } else {
                StepProgress::Failed
            };
        };
        if !sent.authority_matches(stamp, mover)
            || sent.transport == Some(false)
            || sent.server_conflict
        {
            return StepProgress::Failed;
        }
        if pose.point == self.last_pose.point {
            return StepProgress::Pending;
        }
        if pose.point != sent.requested
            || !(provenance.is_server() || provenance == MovementProvenance::BotPrediction)
        {
            return StepProgress::Failed;
        }
        if !revision.is_some_and(|r| r > sent.stamp.state)
            || (!provenance.is_server() && sent.transport != Some(true))
        {
            return StepProgress::Pending;
        }
        if self.phase == IngressPhase::Interior {
            self.crossed_portal |= portal_crossing(self.last_pose.point, pose.point);
        }
        self.last_pose = pose;
        self.sent = None;
        StepProgress::Settled
    }
}
#[derive(Debug, PartialEq, Eq)]
enum StepProgress {
    Settled,
    Pending,
    Failed,
}

fn portal_crossing(a: Vec3, b: Vec3) -> bool {
    wow_navigation::controller::crosses_exact_ground_portal(
        &[
            WorldPosition {
                map: 0,
                point: a,
                orientation: 0.,
            },
            WorldPosition {
                map: 0,
                point: b,
                orientation: 0.,
            },
        ],
        [
            Vec3::new(-8911.732, -144.79999, 82.18177),
            Vec3::new(-8908.532, -144.26666, 82.18177),
        ],
    )
}
pub(super) enum IngressService {
    Requeue,
    Released(bool),
}

fn within_local_context(player: WorldPosition, giver: GiverEnvironmentTarget) -> bool {
    player.map == 0
        && player.point.is_finite()
        && player.point.distance(CAPTURE_START) <= LOCAL_RADIUS
        && giver.entry == 197
        && giver.position.map == 0
        && giver.position.point == NPC
        && giver.quest.is_some()
}
fn same_giver(a: GiverEnvironmentTarget, b: GiverEnvironmentTarget) -> bool {
    a.giver == b.giver
        && a.entry == b.entry
        && a.quest == b.quest
        && a.work == b.work
        && a.world_entry == b.world_entry
        && a.position.map == b.position.map
        && a.position.point == b.position.point
}
impl LaneEngine {
    fn abbey_context(
        &self,
        movement: &PendingMovement,
        player: WorldPosition,
        locomotion: LocomotionMode,
    ) -> Option<(GiverEnvironmentTarget, VisionOwner)> {
        self.ground_prefix_context(movement, locomotion)?;
        if !self
            .abbey_asset_proof
            .as_ref()
            .is_some_and(AbbeyAssetProof::current)
            || !self
                .travel_source_proof
                .as_ref()
                .is_some_and(HashedFileEvidence::current)
            || !self
                .state
                .mission
                .permissions
                .contains(wow_domain::PermissionSet::QUEST | wow_domain::PermissionSet::MOVE)
            || self.state.activation != ActivationStage::Act
            || !self.player_is_on_foot()
            || !matches!(self.state.mission.intent, wow_domain::MissionIntent::Quest)
        {
            return None;
        }
        // Unlike directional vision, exact contact does not require a
        // nonzero heading. The accepted operational pose proof is shared.
        if self.state.authoritative.transport.attached == Some(true)
            || self.transport_passenger_hold(Some(movement))
        {
            return None;
        }
        let provenance = self.fresh_navigation_player_provenance(player)?;
        if !provenance.is_server() && provenance != MovementProvenance::BotPrediction {
            return None;
        }
        if self
            .authoritative_player_id()
            .and_then(|id| self.state.authoritative.entities.0.get(&id))
            .and_then(wow_state::entities::EntityState::in_combat)
            != Some(false)
        {
            return None;
        }
        let giver = self.quest_giver_environment_target(movement, player)?;
        if !within_local_context(player, giver) || !self.abbey_quest_ready(movement, giver) {
            return None;
        }
        Some((
            giver,
            VisionOwner::new(
                movement.runtime.id,
                self.authoritative_player_id()?,
                self.state.stamp(),
                None,
            ),
        ))
    }
    fn abbey_quest_ready(&self, movement: &PendingMovement, giver: GiverEnvironmentTarget) -> bool {
        let quests = &self.state.authoritative.quests;
        let Some(quest) = giver.quest else {
            return false;
        };
        match movement.work.key {
            super::QuestWorkKey::TurnIn { quest: work } => {
                work == quest
                    && quests.journal_authoritative
                    && quests
                        .active
                        .get(&quest)
                        .is_some_and(|progress| progress.complete)
            }
            super::QuestWorkKey::AcquireQuest { quest: work } => {
                work.is_none_or(|work| work == quest)
                    && quests.has_authoritative_log_space()
                    && !quests.active.contains_key(&quest)
                    && !quests.completed.contains(&quest)
                    && quests
                        .offers
                        .get(&quest)
                        .is_some_and(|offer| offer.giver == giver.giver)
            }
            _ => false,
        }
    }
    pub(super) async fn try_abbey_ingress(
        &mut self,
        movement: &mut PendingMovement,
        player: WorldPosition,
        locomotion: LocomotionMode,
        error: &NavigationError,
    ) -> Option<IngressService> {
        if *error != NavigationError::LocalGeometryBlocked
            || movement.vision_repair_attempted
            || movement.abbey_ingress.is_some()
            || movement.turn_in_danger.is_some()
            || !matches!(movement.search_detour, super::SearchDetour::Direct)
        {
            return None;
        }
        let (giver, owner) = self.abbey_context(movement, player, locomotion)?;
        let controller = self.movement_controller.as_ref()?;
        let tables = wow_policy::combat::spells::travel_metadata().map(|data| &data.environment)?;
        let current = controller.local_environment(player, tables);
        let target = controller.local_environment(giver.position, tables);
        if !current.is_fresh(Instant::now(), player)
            || current.environment != LocalEnvironment::Outdoor
            || !target.is_fresh(Instant::now(), giver.position)
            || target.environment != LocalEnvironment::Indoor
            || target.source != EnvironmentSource::WmoGroup
        {
            return None;
        }
        // Capture proof before stop. Queueing a stop does not authorize a
        // new route; retain the original work until stationary evidence.
        let mut handoff = MovementHandoff::capture(&self.state, movement.awaiting_progress);
        let stop = if handoff.operationally_stationary(&self.state.authoritative.position) {
            None
        } else {
            self.last_dispatch = DispatchOutcome::Rejected;
            let action = ActionId(self.next_action);
            let running = self
                .propose_command(wow_domain::GameplayCommand::StopMovement, false)
                .await;
            handoff.disposition =
                MovementHandoff::dispatch_disposition(running, self.last_dispatch);
            if handoff.disposition != MovementStopDisposition::StopQueued {
                self.release_static_geometry_recovery(movement, "abbey_ingress_stop_rejected");
                return Some(IngressService::Released(handoff.driver_alive()));
            }
            Some(IngressStop {
                handoff,
                action,
                transport: None,
            })
        };
        self.cancel_route_job();
        if let Some(controller) = &self.movement_controller {
            controller.invalidate_matching_route(player, movement.route_target());
        }
        self.local_vision.clear();
        movement.reset_route_progress();
        movement.vision_repair_attempted = true;
        movement.route_failures = movement.route_failures.saturating_add(1);
        movement.vision_via = None;
        movement.alternate_destinations.clear();
        movement.abbey_ingress = Some(AbbeyIngress {
            phase: IngressPhase::Exterior,
            giver,
            owner,
            started: Instant::now(),
            last_pose: player,
            sent: None,
            stop,
            crossed_portal: false,
        });
        self.diagnostic(super::DiagnosticStream::Navigation,"abbey_ingress_admitted",serde_json::json!({"version":VERSION,"movement_id":movement.runtime.id.0,"basis":"local_static_advisory","target":EXTERIOR}));
        Some(IngressService::Requeue)
    }
    /// None keeps the same checked movement; Some(…) ends or advances the
    /// intermediate phase without ever reporting actual NPC arrival.
    pub(super) async fn service_abbey_ingress(
        &mut self,
        movement: &mut PendingMovement,
        player: WorldPosition,
        locomotion: LocomotionMode,
    ) -> Option<IngressService> {
        let mut ingress = movement.abbey_ingress?;
        let current = self.abbey_context(movement, player, locomotion);
        if current.is_none_or(|(giver, owner)| {
            !same_giver(giver, ingress.giver) || owner != ingress.owner
        }) || ingress.started.elapsed() >= LEASE
        {
            return Some(IngressService::Released(
                self.fail_abbey_ingress(movement, "abbey_ingress_stale")
                    .await,
            ));
        }
        ingress.giver = current.expect("context checked").0;
        if let Some(stop) = ingress.stop {
            if !stop.handoff.context_matches(&self.state) || stop.transport == Some(false) {
                return Some(IngressService::Released(
                    self.fail_abbey_ingress(movement, "abbey_ingress_stop_context_changed")
                        .await,
                ));
            }
            if !stop.settled(&self.state) {
                return Some(IngressService::Requeue);
            }
            let outside = self.movement_controller.as_ref().is_some_and(|controller| {
                wow_policy::combat::spells::travel_metadata().is_some_and(|data| {
                    let env = controller.local_environment(player, &data.environment);
                    env.is_fresh(Instant::now(), player)
                        && env.environment == LocalEnvironment::Outdoor
                })
            });
            if !outside {
                return Some(IngressService::Released(
                    self.fail_abbey_ingress(movement, "abbey_ingress_stop_not_outdoor")
                        .await,
                ));
            }
            // Stop settling is not distance credited to the entrance leg.
            ingress.last_pose = player;
            ingress.stop = None;
        }
        match ingress.update_pose(
            player,
            self.state.authoritative.position.provenance,
            movement.progress_revision,
            self.state.stamp(),
            self.authoritative_player_id(),
        ) {
            StepProgress::Pending => {
                movement.abbey_ingress = Some(ingress);
                return Some(IngressService::Requeue);
            }
            StepProgress::Failed => {
                return Some(IngressService::Released(
                    self.fail_abbey_ingress(movement, "abbey_ingress_step_evidence_conflict")
                        .await,
                ));
            }
            StepProgress::Settled => {}
        }
        movement.abbey_ingress = Some(ingress);
        if player.point.distance(ingress.target()) > CONTACT_RANGE {
            return None;
        }
        let contact = self.movement_controller.as_ref().is_some_and(|controller| {
            wow_policy::combat::spells::travel_metadata().is_some_and(|data| {
                let env = controller.local_environment(player, &data.environment);
                controller.ground_surface_identity(player) == Some(ingress.phase.surface())
                    && env.is_fresh(Instant::now(), player)
                    && env.environment == ingress.phase.environment()
                    && env.source == EnvironmentSource::WmoGroup
            })
        });
        if !contact || (ingress.phase == IngressPhase::Interior && !ingress.crossed_portal) {
            return Some(IngressService::Released(
                self.fail_abbey_ingress(movement, "abbey_ingress_wrong_contact")
                    .await,
            ));
        }
        // Same owner and exact settled checked pose; continue motion under
        // the same lease, without asserting a separate stop or arrival.
        self.cancel_route_job();
        if let Some(controller) = &self.movement_controller {
            controller.clear_route();
        }
        self.local_vision.clear();
        movement.reset_route_progress();
        if ingress.phase == IngressPhase::Exterior {
            ingress.phase = IngressPhase::Interior;
            movement.abbey_ingress = Some(ingress);
        } else {
            // Exact current giver was re-read above; return to the original
            // semantic route and regular range/dispatch validation.
            movement.abbey_ingress = None;
            movement.destination = ingress.giver.position;
            movement.runtime.destination = ingress.giver.position;
        }
        self.diagnostic(super::DiagnosticStream::Navigation,"abbey_ingress_contact",serde_json::json!({"version":VERSION,"movement_id":movement.runtime.id.0,"phase":format!("{:?}",ingress.phase),"pose":player,"provenance":movement.progress_provenance,"basis":"operational_not_server_traversal"}));
        Some(IngressService::Requeue)
    }
    pub(super) fn finish_abbey_service(
        &mut self,
        movement: PendingMovement,
        outcome: IngressService,
    ) -> bool {
        match outcome {
            IngressService::Requeue => {
                self.pending_movement = Some(movement);
                true
            }
            IngressService::Released(running) => running,
        }
    }
    pub(super) async fn fail_abbey_ingress(
        &mut self,
        movement: &PendingMovement,
        reason: &str,
    ) -> bool {
        // A rejected/unsettled initial stop is already a bounded failed
        // handoff. Do not issue a duplicate stop or claim it succeeded.
        if movement
            .abbey_ingress
            .is_some_and(|ingress| ingress.stop.is_some())
        {
            self.diagnostic(super::DiagnosticStream::Navigation,"abbey_ingress_failed",serde_json::json!({"movement_id":movement.runtime.id.0,"reason":reason,"stop":"unsettled"}));
            self.release_static_geometry_recovery(movement, reason);
            return true;
        }
        // The only admission was a genuine geometry failure. Reuse existing
        // bounded recovery release, including scoped original quest deferral.
        self.fail_static_geometry_recovery(movement, reason, "abbey_ingress_failed")
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::super::{MovementPurpose, QuestWorkKey, tests::test_engine};
    use super::*;
    use wow_domain::*;
    fn pose(point: Vec3) -> WorldPosition {
        WorldPosition {
            map: 0,
            point,
            orientation: 5.019644,
        }
    }
    fn giver() -> GiverEnvironmentTarget {
        GiverEnvironmentTarget {
            giver: EntityId(99),
            entry: 197,
            position: WorldPosition {
                orientation: 1.9241294,
                ..pose(NPC)
            },
            quest: Some(783),
            work: wow_policy::questing::tasks::QuestWorkId(1),
            world_entry: StateRevision(1),
        }
    }
    #[test]
    fn abbey_record_is_exact_local_and_contact_is_not_generic_detour_range() {
        let target = giver();
        assert!(within_local_context(pose(CAPTURE_START), target));
        assert!(!within_local_context(
            pose(Vec3::new(-8950., -132., 83.)),
            target
        ));
        assert!(!within_local_context(
            WorldPosition {
                map: 1,
                ..pose(CAPTURE_START)
            },
            target
        ));
        assert!(!within_local_context(
            pose(CAPTURE_START),
            GiverEnvironmentTarget {
                entry: 198,
                ..target
            }
        ));
        assert!(!within_local_context(
            pose(CAPTURE_START),
            GiverEnvironmentTarget {
                position: pose(Vec3::new(NPC.x + 1., NPC.y, NPC.z)),
                ..target
            }
        ));
        assert!(!within_local_context(
            pose(CAPTURE_START),
            GiverEnvironmentTarget {
                quest: None,
                ..target
            }
        ));
        assert!(
            IngressPhase::Exterior
                .target()
                .distance(IngressPhase::Interior.target())
                > CONTACT_RANGE
        );
        assert!(portal_crossing(EXTERIOR, INTERIOR));
        assert!(!portal_crossing(
            Vec3::new(EXTERIOR.x, EXTERIOR.y, EXTERIOR.z + 4.),
            Vec3::new(INTERIOR.x, INTERIOR.y, INTERIOR.z + 4.)
        ));
    }
    #[test]
    fn abbey_phase_progress_requires_exact_requested_operational_contact() {
        let (engine, _receiver) = test_engine(
            Mission::quest(MissionId(1)),
            wow_state::AuthoritativeState::default(),
        );
        let stamp = engine.state.stamp();
        let mut ingress = AbbeyIngress {
            phase: IngressPhase::Interior,
            giver: giver(),
            owner: VisionOwner::new(MovementId(1), EntityId(1), stamp, None),
            started: Instant::now(),
            last_pose: pose(EXTERIOR),
            sent: None,
            stop: None,
            crossed_portal: false,
        };
        let revision = Some(stamp.state.next());
        let observe = |ingress: &mut AbbeyIngress, p, source, r| {
            ingress.update_pose(p, source, r, stamp, Some(EntityId(1)))
        };
        assert_eq!(
            observe(
                &mut ingress,
                pose(INTERIOR),
                MovementProvenance::BotPrediction,
                revision
            ),
            StepProgress::Failed
        );
        let sent = ShortRecoveryDispatch {
            action: ActionId(2),
            stamp,
            mover: EntityId(1),
            requested: INTERIOR,
            transport: None,
            server_conflict: false,
        };
        ingress.record_step(sent);
        ingress.transport_result(ActionId(1), true);
        assert_eq!(
            observe(
                &mut ingress,
                pose(INTERIOR),
                MovementProvenance::BotPrediction,
                revision
            ),
            StepProgress::Pending
        );
        ingress.transport_result(ActionId(2), true);
        assert_eq!(
            observe(
                &mut ingress,
                pose(EXTERIOR),
                MovementProvenance::BotPrediction,
                revision
            ),
            StepProgress::Pending
        );
        assert_eq!(
            observe(
                &mut ingress,
                pose(INTERIOR),
                MovementProvenance::BotPrediction,
                Some(stamp.state)
            ),
            StepProgress::Pending
        );
        assert_eq!(
            observe(
                &mut ingress,
                pose(INTERIOR),
                MovementProvenance::PlayerPrediction,
                revision
            ),
            StepProgress::Failed
        );
        assert_eq!(
            observe(
                &mut ingress,
                pose(INTERIOR),
                MovementProvenance::ProxyPrediction,
                revision
            ),
            StepProgress::Failed
        );
        assert!(!ingress.crossed_portal);
        assert_eq!(
            observe(
                &mut ingress,
                WorldPosition {
                    map: 1,
                    ..pose(INTERIOR)
                },
                MovementProvenance::BotPrediction,
                revision
            ),
            StepProgress::Failed
        );
        assert_eq!(
            observe(
                &mut ingress,
                pose(INTERIOR),
                MovementProvenance::BotPrediction,
                revision
            ),
            StepProgress::Settled
        );
        assert!(ingress.crossed_portal);
        assert!(ingress.sent.is_none());
        ingress.last_pose = pose(EXTERIOR);
        ingress.record_step(sent);
        ingress.transport_result(ActionId(2), false);
        assert_eq!(
            observe(
                &mut ingress,
                pose(INTERIOR),
                MovementProvenance::Server,
                revision
            ),
            StepProgress::Failed
        );
        ingress.record_step(sent);
        ingress.note_server_position(pose(EXTERIOR), stamp.state.next());
        assert_eq!(
            observe(
                &mut ingress,
                pose(INTERIOR),
                MovementProvenance::Server,
                revision
            ),
            StepProgress::Failed
        );
    }
    #[test]
    fn abbey_initial_stop_requires_exact_receipt_and_stationary_evidence() {
        let (mut engine, _receiver) = test_engine(
            Mission::quest(MissionId(1)),
            wow_state::AuthoritativeState::default(),
        );
        engine.state.authoritative.session.in_world = true;
        engine.state.authoritative.session.character_guid = Some(1);
        engine.state.authoritative.position.player = Some(pose(EXTERIOR));
        engine.state.authoritative.position.client_time = 10;
        engine.state.authoritative.position.provenance = MovementProvenance::Server;
        engine.state.authoritative.position.moving = true;
        let mut handoff = MovementHandoff::capture(&engine.state, true);
        handoff.disposition = MovementHandoff::dispatch_disposition(true, DispatchOutcome::Sent);
        let mut stop = IngressStop {
            handoff,
            action: ActionId(2),
            transport: None,
        };
        assert!(!stop.settled(&engine.state));
        engine.state.authoritative.position.client_time = 11;
        engine.state.authoritative.position.provenance = MovementProvenance::BotPrediction;
        engine.state.authoritative.position.moving = false;
        stop.transport_result(ActionId(1), true);
        assert!(!stop.settled(&engine.state));
        stop.transport_result(ActionId(2), true);
        assert!(stop.settled(&engine.state));
        stop.transport_result(ActionId(2), false);
        assert!(!stop.settled(&engine.state));
        assert_eq!(
            MovementHandoff::dispatch_disposition(true, DispatchOutcome::Rejected),
            MovementStopDisposition::StopRejected
        );
        assert_eq!(
            MovementHandoff::dispatch_disposition(false, DispatchOutcome::Sent),
            MovementStopDisposition::TransportClosed
        );
    }
    #[tokio::test]
    #[ignore = "requires verified deployed map0 local assets; offline engine proof only"]
    async fn abbey_real_asset_admission_is_scoped_and_keeps_true_goal() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = MovementController::new_with_mmaps_and_vmaps(
            wow_navigation::TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap();
        let player = pose(EXTERIOR);
        let target = giver();
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.session.world_entry_revision = Some(StateRevision(1));
        state.position.player = Some(player);
        state.position.client_time = 100;
        state.position.provenance = wow_state::position::MovementProvenance::Server;
        state.entities.0.insert(
            EntityId(1),
            wow_state::entities::EntityState {
                id: EntityId(1),
                unit_flags: Some(0),
                mount_display_id: Some(0),
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            target.giver,
            wow_state::entities::EntityState {
                id: target.giver,
                entry: 197,
                kind: wow_state::entities::EntityKind::Unit,
                interactable: true,
                position: Some(target.position),
                ..Default::default()
            },
        );
        state.quests.journal_authoritative = true;
        state.quests.active.insert(
            783,
            wow_state::quests::QuestProgress {
                complete: true,
                ..Default::default()
            },
        );
        let (engine, _receiver) = test_engine(Mission::quest(MissionId(1)), state);
        let mut engine = engine
            .with_movement_controller(controller)
            .with_travel_data_source(&root.join("dbc"));
        assert!(
            engine
                .abbey_asset_proof
                .as_ref()
                .is_some_and(AbbeyAssetProof::current)
        );
        let observed_at = Instant::now();
        engine.observe_vision_player_pose(player, 100, true);
        let work = engine.set_work(QuestWorkKey::TurnIn { quest: 783 });
        engine.queue_world_movement(
            target.position,
            4.,
            Some(GameplayCommand::TurnInQuest {
                quest: 783,
                giver: target.giver,
            }),
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::ApproachGroundedTarget,
        );
        let mut movement = engine.pending_movement.take().unwrap();
        assert!(
            engine
                .abbey_context(&movement, player, LocomotionMode::Ground)
                .is_some()
        );
        engine.state.pause.insert(PauseReasons::PLAYER_CONTROL);
        assert!(
            engine
                .abbey_context(&movement, player, LocomotionMode::Ground)
                .is_none()
        );
        engine.state.pause.remove(PauseReasons::PLAYER_CONTROL);
        engine.state.authoritative.group.lifecycle = wow_state::group::GroupLifecycle::Active;
        assert!(
            engine
                .abbey_context(&movement, player, LocomotionMode::Ground)
                .is_none()
        );
        engine.state.authoritative.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
        engine.state.authoritative.transport.attached = Some(true);
        assert!(
            engine
                .abbey_context(&movement, player, LocomotionMode::Ground)
                .is_none()
        );
        engine.state.authoritative.transport.attached = Some(false);
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .unit_flags = Some(0x0008_0000);
        assert!(
            engine
                .abbey_context(&movement, player, LocomotionMode::Ground)
                .is_none()
        );
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .unit_flags = Some(0);
        let original = movement.requested_goal.point;
        assert!(
            engine
                .try_abbey_ingress(
                    &mut movement,
                    player,
                    LocomotionMode::Ground,
                    &NavigationError::RoutePlanningCancelled
                )
                .await
                .is_none()
        );
        assert!(matches!(
            engine
                .try_abbey_ingress(
                    &mut movement,
                    player,
                    LocomotionMode::Ground,
                    &NavigationError::LocalGeometryBlocked
                )
                .await,
            Some(IngressService::Requeue)
        ));
        assert_eq!(movement.requested_goal.point, original);
        assert_eq!(movement.destination, target.position);
        assert_eq!(movement.route_target(), EXTERIOR);
        assert!(
            engine
                .try_abbey_ingress(
                    &mut movement,
                    player,
                    LocomotionMode::Ground,
                    &NavigationError::LocalGeometryBlocked
                )
                .await
                .is_none()
        );
        assert!(
            engine
                .navigation_vision_context(&movement, player, LocomotionMode::Ground)
                .is_none(),
            "directional vision must still reject zero heading"
        );
        let context_before = engine.abbey_context(&movement, player, LocomotionMode::Ground);
        let pose_age = observed_at.elapsed();
        println!(
            "post_admission_pose_age={pose_age:?} context_current={} vision_max_age={:?}",
            context_before.is_some(),
            wow_navigation::detour::VISION_MAX_AGE
        );
        // The fixture can spend real wall time cold-loading local static
        // assets. A live session would need a newer accepted observation.
        // Do not loosen the production gate or rewrite a stale timestamp.
        if context_before.is_none() && pose_age > wow_navigation::detour::VISION_MAX_AGE {
            engine.state.authoritative.position.client_time = 101;
            engine.observe_vision_player_pose(player, 101, true);
            assert!(
                engine
                    .abbey_context(&movement, player, LocomotionMode::Ground)
                    .is_some(),
                "new genuinely accepted synthetic server observation did not restore context"
            );
            println!(
                "fresh_synthetic_server_observation=101 restored exact context; no live-server claim"
            );
        }
        assert!(engine.fresh_navigation_player_provenance(player).is_some());
        let service = engine
            .service_abbey_ingress(&mut movement, player, LocomotionMode::Ground)
            .await;
        assert!(
            matches!(service, Some(IngressService::Requeue)),
            "first service failed: {:?}",
            engine.last_wait_reason
        );
        assert_eq!(movement.route_target(), INTERIOR);
        assert_eq!(movement.destination, target.position);
        assert_eq!(movement.requested_goal.point, original);
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&target.giver)
            .unwrap()
            .position = Some(pose(Vec3::new(NPC.x + 1., NPC.y, NPC.z)));
        assert!(matches!(
            engine
                .service_abbey_ingress(&mut movement, player, LocomotionMode::Ground)
                .await,
            Some(IngressService::Released(_))
        ));
    }
}
