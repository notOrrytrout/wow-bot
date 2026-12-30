pub use super::admission_receipts::AdmissionIdentity;
use super::admission_receipts::{AdmissionRecord, AdmissionScope, ReceiptAdmissionLedger};
use super::player::CastActivity;
use super::state::{ConfiguredSessionState, ManualAirborneHold, ManualAirborneSample};
use crate::{
    ownership::{ClientKind, ControlMode},
    transport_gate::{authorize, is_explicit_debug_command},
};
use std::time::Instant;
use tokio::sync::mpsc;
use wow_control_proto::{
    ActionTransportResult, LootPhysicalSnapshot, OwnershipSnapshot as WireOwnership,
    PhysicalLootLease, ProxyToWorker, SupervisorCommand, WorkerToProxy,
};
use wow_domain::{ActionId, GameplayCommand, MovementEpoch, OwnershipGeneration, PauseReasons};
use wow_infra::logging::structured::{DiagnosticLogger, DiagnosticStream};
use wow_state::{LocalMovementPrediction, ProtocolObservation, position::MovementProvenance};

/// Proxy-local input revision shared by the actor and actual upstream
/// writer. Ownership publications do not replace this counter.
#[derive(Clone, Debug, Default)]
pub struct ManualInputRevision(std::sync::Arc<std::sync::atomic::AtomicU64>);
impl ManualInputRevision {
    pub fn stamp(
        &self,
        mut owner: crate::ownership::OwnershipSnapshot,
    ) -> crate::ownership::OwnershipSnapshot {
        owner.manual_input_revision = self.0.load(std::sync::atomic::Ordering::Acquire);
        owner
    }
    fn record(&self) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }
    /// Under the movement gate, use the actual write result and validated
    /// current manual continuation context, not a later actor observation.
    pub fn record_written_continuation(
        &self,
        written: bool,
        current_continuation: bool,
        previous: Option<wow_domain::WorldPosition>,
        accepted: Option<wow_domain::WorldPosition>,
    ) -> bool {
        if written
            && current_continuation
            && previous.zip(accepted).is_some_and(|(before, after)| {
                before.map == after.map
                    && before.point.is_finite()
                    && after.point.is_finite()
                    && before.point.distance(after.point) > 0.01
            })
        {
            self.record();
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BotOffOutcome {
    pub manual_committed: bool,
    pub stop_queued: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerLifecycle {
    Unavailable,
    Starting(wow_domain::WorkerGeneration),
    Ready(wow_domain::WorkerGeneration),
    Retired(wow_domain::WorkerGeneration),
}
impl WorkerLifecycle {
    pub fn live_for(self, expected: Option<wow_domain::WorkerGeneration>) -> bool {
        matches!(self, Self::Starting(generation) | Self::Ready(generation) if Some(generation) == expected)
    }
    pub fn ready_for(self, expected: Option<wow_domain::WorkerGeneration>) -> bool {
        matches!(self, Self::Ready(generation) if Some(generation) == expected)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriterSessionId(pub u64);

#[derive(Debug, Default)]
struct WriterSessionState {
    issued: u64,
    registered: u64,
    active: Option<(WriterSessionId, Option<u64>)>,
    physical_revision: u64,
    physical_queued_revision: u64,
    physical_lease: Option<PhysicalLootLease>,
}

/// Per-lane upstream socket incarnation, unchanged by a world transfer.
#[derive(Debug, Clone, Default)]
pub struct WriterSessions(std::sync::Arc<std::sync::Mutex<WriterSessionState>>);
impl WriterSessions {
    pub fn allocate(&self) -> Option<WriterSessionId> {
        let mut state = self.0.lock().unwrap();
        state.issued = state.issued.checked_add(1)?;
        Some(WriterSessionId(state.issued))
    }
    fn register(&self, writer: WriterSessionId, attended: Option<u64>) -> bool {
        let mut state = self.0.lock().unwrap();
        if writer.0 <= state.registered || writer.0 > state.issued {
            return false;
        }
        let Some(revision) = state.physical_revision.checked_add(1) else {
            return false;
        };
        state.registered = writer.0;
        state.active = Some((writer, attended));
        state.physical_revision = revision;
        state.physical_lease = None;
        true
    }
    pub(crate) fn update_physical_loot(
        &self,
        writer: WriterSessionId,
        lease: Option<PhysicalLootLease>,
    ) -> bool {
        let mut state = self.0.lock().unwrap();
        if !state.active.is_some_and(|(current, _)| current == writer) {
            return false;
        }
        if state.physical_lease == lease {
            return true;
        }
        let Some(revision) = state.physical_revision.checked_add(1) else {
            return false;
        };
        state.physical_revision = revision;
        state.physical_lease = lease;
        true
    }

    fn pending_physical_loot(
        &self,
        account: wow_domain::AccountId,
        lane: wow_domain::LaneId,
        worker: wow_domain::WorkerGeneration,
    ) -> Option<LootPhysicalSnapshot> {
        let state = self.0.lock().unwrap();
        (state.physical_revision > state.physical_queued_revision).then_some(LootPhysicalSnapshot {
            account,
            lane,
            worker,
            revision: state.physical_revision,
            writer: state.registered,
            active: state.active.is_some(),
            lease: state.physical_lease,
        })
    }

    fn mark_physical_queued(&self, revision: u64) {
        let mut state = self.0.lock().unwrap();
        if revision <= state.physical_revision {
            state.physical_queued_revision = state.physical_queued_revision.max(revision);
        }
    }

    fn publish_physical_loot(
        &self,
        account: wow_domain::AccountId,
        lane: wow_domain::LaneId,
        worker: wow_domain::WorkerGeneration,
        output: &mpsc::Sender<ProxyToWorker>,
    ) -> bool {
        let Some(snapshot) = self.pending_physical_loot(account, lane, worker) else {
            return false;
        };
        if output
            .try_send(ProxyToWorker::LootPhysicalState(snapshot))
            .is_ok()
        {
            self.mark_physical_queued(snapshot.revision);
            true
        } else {
            false
        }
    }

    pub(crate) fn physical_revision(&self, writer: WriterSessionId) -> Option<u64> {
        let state = self.0.lock().unwrap();
        state
            .active
            .is_some_and(|(current, _)| current == writer)
            .then_some(state.physical_revision)
    }

    #[cfg(test)]
    pub(crate) fn register_test_writer(&self, writer: WriterSessionId) -> bool {
        self.register(writer, None)
    }

    pub fn current(&self) -> Option<WriterSessionId> {
        self.0.lock().unwrap().active.map(|(writer, _)| writer)
    }
    fn matches(&self, writer: WriterSessionId, attended: Option<u64>) -> bool {
        self.0.lock().unwrap().active == Some((writer, attended))
    }
    fn revoke(&self, writer: WriterSessionId) -> bool {
        let mut state = self.0.lock().unwrap();
        if state.active.is_some_and(|(existing, _)| existing == writer) {
            state.active = None;
            state.physical_lease = None;
            state.physical_revision = state.physical_revision.saturating_add(1);
            true
        } else {
            false
        }
    }
    fn revoke_attended(&self, connection: u64) -> bool {
        let mut state = self.0.lock().unwrap();
        if state
            .active
            .is_some_and(|(_, attended)| attended == Some(connection))
        {
            state.active = None;
            state.physical_lease = None;
            state.physical_revision = state.physical_revision.saturating_add(1);
            true
        } else {
            false
        }
    }
}

pub enum SessionMessage {
    RegisterWriter {
        writer: WriterSessionId,
        committed: tokio::sync::oneshot::Sender<(MovementEpoch, u64)>,
    },
    Writer {
        writer: WriterSessionId,
        event: Box<SessionMessage>,
    },
    Attended {
        connection: u64,
        event: Box<SessionMessage>,
    },
    Worker(WorkerToProxy),
    WorkerUnavailable,
    PlayerAttached {
        connection: u64,
    },
    PreparePlayerLogin {
        connection: u64,
        ready: tokio::sync::oneshot::Sender<bool>,
    },
    PlayerDetached {
        connection: u64,
    },
    PlayerMovement {
        at: Instant,
        airborne: Option<ManualAirborneSample>,
        committed: tokio::sync::oneshot::Sender<()>,
    },
    PlayerCast {
        at: Instant,
        committed: tokio::sync::oneshot::Sender<()>,
    },
    PlayerTalentInput {
        at: Instant,
        committed: tokio::sync::oneshot::Sender<()>,
    },
    PlayerAirborneWriteAbandoned(ManualAirborneSample),
    PlayerMovementContinued {
        at: Instant,
        generation: OwnershipGeneration,
    },
    ChannelActivity {
        caster: wow_domain::EntityId,
        world: u64,
        owner: OwnershipGeneration,
        activity: CastActivity,
    },
    BotOn {
        committed: Option<tokio::sync::oneshot::Sender<bool>>,
    },
    BotOff {
        committed: Option<tokio::sync::oneshot::Sender<BotOffOutcome>>,
    },
    Tick(Instant),
    UpstreamConnected(bool),
    WorldAuthoritative(bool),
    WorldTransferReady {
        world: u64,
    },
    HeadlessReady {
        character_guid: u64,
        default_mission: wow_domain::MissionId,
        committed: tokio::sync::oneshot::Sender<bool>,
    },
    WorldTransition {
        hold_for_server: bool,
        committed: tokio::sync::oneshot::Sender<(MovementEpoch, u64)>,
    },
    Observation(ProtocolObservation),
    LootSemantic(wow_control_proto::LootSemanticEvent),
    TrainerAdmission(wow_control_proto::TrainerAdmissionEvent),
    MovementPrediction {
        world: u64,
        fall_land: bool,
        player_sequence: Option<u64>,
        prediction: LocalMovementPrediction,
    },
    ForgetReconnectMemory {
        committed: tokio::sync::oneshot::Sender<wow_control_proto::MemoryForgetOutcome>,
    },
    Shutdown,
}

impl SessionMessage {
    fn requires_writer(&self) -> bool {
        matches!(
            self,
            Self::UpstreamConnected(_)
                | Self::WorldAuthoritative(_)
                | Self::WorldTransferReady { .. }
                | Self::WorldTransition { .. }
                | Self::HeadlessReady { .. }
                | Self::MovementPrediction { .. }
                | Self::ChannelActivity { .. }
                | Self::Observation(_)
                | Self::LootSemantic(_)
                | Self::TrainerAdmission(_)
        )
    }
}

#[derive(Clone, Debug)]
pub enum GameplayDispatch {
    Unfenced(GameplayCommand),
    ProxyHandoffStop {
        owner: crate::ownership::OwnershipSnapshot,
        world: u64,
        scope: wow_domain::OwnedStopScope,
    },
    BotAction {
        writer: WriterSessionId,
        admission: Option<Box<AdmissionIdentity>>,
        command: GameplayCommand,
        action_id: Option<ActionId>,
        owned_stop_scope: Option<wow_domain::OwnedStopScope>,
        generation: OwnershipGeneration,
        movement_epoch: MovementEpoch,
        sequence: u64,
        world_generation: u64,
    },
}

impl GameplayDispatch {
    pub fn command(&self) -> &GameplayCommand {
        match self {
            Self::Unfenced(command) | Self::BotAction { command, .. } => command,
            Self::ProxyHandoffStop { .. } => &GameplayCommand::StopMovement,
        }
    }

    pub fn into_command(self) -> GameplayCommand {
        match self {
            Self::Unfenced(command) | Self::BotAction { command, .. } => command,
            Self::ProxyHandoffStop { .. } => GameplayCommand::StopMovement,
        }
    }

    pub fn proxy_handoff_stop(
        owner: crate::ownership::OwnershipSnapshot,
        world: u64,
        player: wow_domain::EntityId,
        map: u32,
    ) -> Option<Self> {
        (owner.permits(ClientKind::Player) && player.0 != 0).then_some(Self::ProxyHandoffStop {
            owner,
            world,
            scope: wow_domain::OwnedStopScope { player, map },
        })
    }

    pub fn is_proxy_handoff_stop(&self) -> bool {
        matches!(self, Self::ProxyHandoffStop { .. })
    }

    pub fn requires_write_fence(&self) -> bool {
        self.bot_stamp().is_some() || self.is_proxy_handoff_stop()
    }

    pub fn owned_stop_matches(
        &self,
        player: Option<wow_domain::EntityId>,
        controlled: Option<wow_domain::EntityId>,
        position: Option<wow_domain::WorldPosition>,
        flags: u32,
    ) -> bool {
        match self {
            Self::BotAction {
                owned_stop_scope: Some(scope),
                command: GameplayCommand::StopMovement,
                ..
            }
            | Self::ProxyHandoffStop { scope, .. } => {
                controlled.is_none()
                    && flags & 0x0000_0200 == 0
                    && !wow_state::position::has_ground_falling_flag(flags)
                    && player == Some(scope.player)
                    && position.is_some_and(|pose| pose.map == scope.map)
            }
            Self::BotAction {
                owned_stop_scope: Some(_),
                ..
            } => false,
            _ => true,
        }
    }

    pub fn bot_stamp(&self) -> Option<(OwnershipGeneration, MovementEpoch, u64, u64)> {
        match self {
            Self::BotAction {
                generation,
                movement_epoch,
                sequence,
                world_generation,
                ..
            } => Some((*generation, *movement_epoch, *sequence, *world_generation)),
            Self::Unfenced(_) | Self::ProxyHandoffStop { .. } => None,
        }
    }

    pub fn is_current(
        &self,
        owner: crate::ownership::OwnershipSnapshot,
        world_generation: u64,
    ) -> bool {
        match self {
            Self::Unfenced(command) => !is_explicit_debug_command(command),
            Self::ProxyHandoffStop {
                owner: captured,
                world,
                ..
            } => {
                owner == *captured
                    && owner.permits(ClientKind::Player)
                    && *world == world_generation
            }
            Self::BotAction {
                generation,
                movement_epoch,
                world_generation: stamped_world_generation,
                ..
            } => {
                owner.permits(ClientKind::Bot)
                    && owner.generation == *generation
                    && owner.movement_epoch == *movement_epoch
                    && *stamped_world_generation == world_generation
            }
        }
    }

    /// Actual relay admission gate: the configured worker is still Ready at
    /// the current generation, in addition to the existing owner/world fence.
    /// Proxy-local and human control do not depend on autonomous readiness.
    pub fn is_current_for_worker(
        &self,
        owner: crate::ownership::OwnershipSnapshot,
        world: u64,
        lifecycle: WorkerLifecycle,
        expected: Option<wow_domain::WorkerGeneration>,
    ) -> bool {
        (!matches!(self, Self::BotAction { .. }) || lifecycle.ready_for(expected))
            && self.is_current(owner, world)
    }

    pub fn admission_identity(&self) -> Option<AdmissionIdentity> {
        match self {
            Self::BotAction { admission, .. } => admission.as_deref().copied(),
            _ => None,
        }
    }

    pub fn is_current_for_writer(
        &self,
        owner: crate::ownership::OwnershipSnapshot,
        world: u64,
        lifecycle: WorkerLifecycle,
        expected: Option<wow_domain::WorkerGeneration>,
        writer: WriterSessionId,
        current_writer: Option<WriterSessionId>,
    ) -> bool {
        current_writer == Some(writer)
            && !matches!(self, Self::BotAction { writer: captured, .. } if *captured != writer)
            && self.is_current_for_worker(owner, world, lifecycle, expected)
    }

    pub fn is_new_sequence(&self, last: &mut Option<(u64, u64, u64)>) -> bool {
        let Self::BotAction {
            generation,
            movement_epoch,
            sequence,
            ..
        } = self
        else {
            return true;
        };
        let owner_stamp = (generation.get(), movement_epoch.get());
        if let Some((last_generation, last_epoch, last_sequence)) = last
            && (*last_generation, *last_epoch) == owner_stamp
        {
            if *sequence <= *last_sequence {
                return false;
            }
            *last_sequence = *sequence;
            return true;
        }
        *last = Some((owner_stamp.0, owner_stamp.1, *sequence));
        true
    }
}

fn bot_movement_rejection_reason(
    owner: crate::ownership::OwnershipSnapshot,
    epoch: MovementEpoch,
    destination_is_finite: bool,
) -> Option<&'static str> {
    if !owner.permits(ClientKind::Bot) {
        Some("bot does not own movement")
    } else if owner.movement_epoch != epoch {
        Some("movement epoch is stale")
    } else if !destination_is_finite {
        Some("destination is not finite")
    } else {
        None
    }
}

pub struct ConfiguredSessionActor {
    pub state: ConfiguredSessionState,
    pub rx: mpsc::Receiver<SessionMessage>,
    pub worker_tx: Option<mpsc::Sender<ProxyToWorker>>,
    pub upstream_tx: mpsc::Sender<GameplayDispatch>,
    pub supervisor_tx: mpsc::Sender<SupervisorCommand>,
    pub diagnostics: DiagnosticLogger,
    pub assistance_armed: tokio::sync::watch::Sender<bool>,
    pub ownership_state: tokio::sync::watch::Sender<crate::ownership::OwnershipSnapshot>,
    pub movement_gate: std::sync::Arc<tokio::sync::Mutex<()>>,
    pub manual_input_revision: ManualInputRevision,
    pub worker_lifecycle: tokio::sync::watch::Receiver<WorkerLifecycle>,
    pub writer_sessions: WriterSessions,
    pub(crate) admission_receipts: ReceiptAdmissionLedger,
    pub world_generation: u64,
    pub movement_sequence: u64,
    pub last_worker_movement_sequence: Option<(wow_domain::WorkerGeneration, u64)>,
}

impl ConfiguredSessionActor {
    async fn lock_movement_gate(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.movement_gate.clone().lock_owned().await
    }

    fn worker_ready(&self) -> bool {
        self.state.worker_running && self.worker_lifecycle.borrow().ready_for(self.state.worker)
    }

    fn admission_scope(&self) -> Option<AdmissionScope> {
        let owner = self.state.ownership.snapshot();
        if !self.worker_ready() || !owner.permits(ClientKind::Bot) || self.state.world_transfer_held
        {
            return None;
        }
        Some(AdmissionScope {
            account: self.state.account,
            lane: self.state.lane,
            worker: self.state.worker?,
            writer: self.writer_sessions.current()?,
            world: self.world_generation,
            owner: owner.generation,
            epoch: owner.movement_epoch,
        })
    }

    fn record_admission_changes(&self, changes: Vec<AdmissionRecord>) {
        super::admission_receipts::record_admission_changes(&self.diagnostics, changes);
    }

    fn next_movement_sequence(&mut self) -> u64 {
        self.movement_sequence = self.movement_sequence.wrapping_add(1).max(1);
        self.movement_sequence
    }

    pub async fn run(mut self) {
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    if let (Some(worker), Some(output)) = (self.state.worker, self.worker_tx.as_ref()) {
                        self.writer_sessions.publish_physical_loot(self.state.account, self.state.lane, worker, output);
                    }
                    if self.handle(SessionMessage::Tick(Instant::now())).await { break; }
                }
                msg = self.rx.recv() => {
                    let Some(msg) = msg else { break; };
                    if self.handle(msg).await { break; }
                }
            }
        }
    }

    async fn handle(&mut self, msg: SessionMessage) -> bool {
        let (attended, msg) = match msg {
            SessionMessage::Attended { connection, event } => {
                if !self.state.player.is_current(connection) {
                    return false;
                }
                (Some(connection), *event)
            }
            other => (None, other),
        };
        let (writer, msg) = match msg {
            SessionMessage::Writer { writer, event } => {
                if !self.writer_sessions.matches(writer, attended) {
                    return false;
                }
                (Some(writer), *event)
            }
            other => (None, other),
        };
        if msg.requires_writer() && writer.is_none() {
            return false;
        }
        let finished = match msg {
            SessionMessage::Attended { .. } | SessionMessage::Writer { .. } => false,
            SessionMessage::RegisterWriter { writer, committed } => {
                let _movement_guard = self.lock_movement_gate().await;
                // A canceled startup that has not registered cannot replace
                // a healthy writer. An attached player owns this login gate.
                if committed.is_closed() || (attended.is_none() && self.state.player.count() != 0) {
                    return false;
                }
                if !self.writer_sessions.register(writer, attended) {
                    return false;
                }
                self.state.upstream_connected = true;
                self.state.world_authoritative = false;
                self.state.world_transfer_held = false;
                self.state.observed_character = None;
                self.state.observed_player_map = None;
                self.clear_manual_holds();
                self.state.ownership.fence_movement();
                self.world_generation = self.world_generation.wrapping_add(1).max(1);
                let epoch = self.state.ownership.snapshot().movement_epoch;
                self.publish_ownership().await;
                self.publish_session_state().await;
                let _ = committed.send((epoch, self.world_generation));
                false
            }
            SessionMessage::WorkerUnavailable => {
                let _movement_guard = self.lock_movement_gate().await;
                self.state.worker_running = false;
                self.state.worker = None;
                self.worker_tx = None;
                self.state.player.enter_attended_manual();
                let ticket = self.state.ownership.begin(ControlMode::Manual);
                self.state.ownership.commit(ticket);
                self.publish_ownership().await;
                tracing::warn!(lane=?self.state.lane, "worker unavailable; bot control disabled");
                false
            }
            SessionMessage::Worker(msg) => self.handle_worker(msg).await,
            SessionMessage::PlayerAttached { connection } => {
                self.attach_player(connection).await;
                false
            }
            SessionMessage::PreparePlayerLogin { connection, ready } => {
                let paused = self.attach_player(connection).await;
                let _ = ready.send(paused);
                false
            }
            SessionMessage::PlayerDetached { connection } => {
                let _movement_guard = self.lock_movement_gate().await;
                let final_connection = self.state.player.detach(connection);
                let revoked = self.writer_sessions.revoke_attended(connection);
                self.diagnostics.record(
                    DiagnosticStream::ProxySession,
                    self.state.lane,
                    "player_detached",
                    serde_json::json!({
                        "final_connection": final_connection,
                    }),
                );
                if revoked || (final_connection && self.writer_sessions.current().is_none()) {
                    self.state.upstream_connected = false;
                    self.state.world_authoritative = false;
                    self.state.world_transfer_held = false;
                    self.clear_manual_holds();
                    self.state.observed_character = None;
                    self.state.observed_player_map = None;
                    self.world_generation = self.world_generation.wrapping_add(1).max(1);
                    self.publish_session_state().await;
                    if final_connection {
                        if self.worker_ready() && !self.state.player.operator_manual_off {
                            self.state.ownership.player_logout_reclaiming(true);
                            self.state.ownership.reconnect();
                        } else {
                            self.state.ownership.player_logout_no_bot();
                        }
                    } else {
                        self.state.ownership.fence_movement();
                    }
                    self.publish_ownership().await;
                }
                false
            }
            input @ (SessionMessage::PlayerMovement { .. }
            | SessionMessage::PlayerCast { .. }
            | SessionMessage::PlayerTalentInput { .. }) => {
                let (at, committed, event, talent_input, airborne) = match input {
                    SessionMessage::PlayerMovement {
                        at,
                        committed,
                        airborne,
                    } => (at, committed, "player_movement_takeover", false, airborne),
                    SessionMessage::PlayerCast { at, committed } => {
                        (at, committed, "player_cast_takeover", false, None)
                    }
                    SessionMessage::PlayerTalentInput { at, committed } => {
                        (at, committed, "player_talent_takeover", true, None)
                    }
                    _ => unreachable!(),
                };
                let movement_guard = self.lock_movement_gate().await;
                self.manual_input_revision.record();
                let changed = self.state.take_manual_movement(at);
                if let Some(sample) =
                    airborne.filter(|sample| sample.world == self.world_generation)
                {
                    let owner = self.state.ownership.snapshot();
                    if owner.permits(ClientKind::Player) {
                        self.state.manual_airborne_intent = Some(ManualAirborneHold {
                            sample,
                            owner: owner.generation,
                            epoch: owner.movement_epoch,
                            started: at,
                            diagnosed: false,
                            written: None,
                        });
                    }
                }
                // These inputs have already passed the bridge's validation. Fence
                // local bot output before releasing the human input, regardless
                // of backpressure in the worker or supervisor queues.
                let notification = if changed {
                    Some(self.publish_local_ownership())
                } else {
                    // Same owner is still new explicit input for proxy-local
                    // queued handoff stops. Publish before input ACK.
                    self.ownership_state.send_replace(
                        self.manual_input_revision
                            .stamp(self.state.ownership.snapshot()),
                    );
                    None
                };
                let _ = committed.send(());
                drop(movement_guard);
                // Preserve talent invalidation even if control was already manual.
                // Deliver it before the ownership notification, as before.
                if talent_input {
                    self.send_worker(ProxyToWorker::observation(
                        ProtocolObservation::PlayerTalentInput,
                    ))
                    .await;
                }
                if let Some(owner) = notification {
                    self.diagnostics.record(
                        DiagnosticStream::ProxyMovement,
                        self.state.lane,
                        event,
                        serde_json::json!({
                            "generation": owner.generation.get(),
                            "movement_epoch": owner.movement_epoch.get(),
                            "idle_resume_armed": self.state.player.idle_resume_armed,
                            "idle_resume_ms": self.state.player.idle_window.as_millis() as u64,
                        }),
                    );
                    self.send_worker(ProxyToWorker::OwnershipChanged(owner))
                        .await;
                    let _ = self.update_player_pause(true).await;
                }
                false
            }
            SessionMessage::PlayerAirborneWriteAbandoned(sample) => {
                if self
                    .state
                    .manual_airborne_intent
                    .is_some_and(|pending| pending.sample == sample)
                {
                    self.state.manual_airborne_intent = None;
                }
                false
            }
            SessionMessage::PlayerMovementContinued { at, generation } => {
                let owner = self.state.ownership.snapshot();
                // This is only a keepalive for a manual window already opened
                // by explicit input. It never takes control from either owner.
                if owner.generation == generation
                    && owner.attended_control
                        == crate::ownership::AttendedControlState::PlayerAttachedBotOnUserMoving
                    && self.state.player.idle_resume_armed
                    && self
                        .state
                        .player
                        .last_movement
                        .is_none_or(|last| at >= last)
                {
                    self.state.player.moved(at);
                }
                false
            }
            SessionMessage::ChannelActivity {
                caster,
                world,
                owner,
                activity,
            } => {
                let current = self.state.ownership.snapshot();
                if attended.is_some()
                    && world == self.world_generation
                    && !self.state.world_transfer_held
                    && self.state.world_authoritative
                    && self.state.observed_character == Some(caster)
                    && current.generation == owner
                    && current.permits(ClientKind::Player)
                    && self.state.player.idle_resume_armed
                    && !self.state.player.explicit_manual_off
                {
                    // Scope only the idle handoff. This is not a gameplay result.
                    self.state.player.observe_cast(activity);
                }
                false
            }
            SessionMessage::BotOn { committed: reply } => {
                let committed = self.enable_bot_control(true).await;
                if let Some(reply) = reply {
                    let _ = reply.send(committed);
                }
                false
            }
            SessionMessage::BotOff { committed: reply } => {
                let _movement_guard = self.lock_movement_gate().await;
                self.state.player.bot_off();
                let ticket = self.state.ownership.begin(ControlMode::Manual);
                self.publish_ownership().await;
                let _ = self.update_player_pause(true).await;
                let committed = self.state.ownership.commit(ticket);
                let owner = self.state.ownership.snapshot();
                if committed {
                    if let Some(airborne) = self.state.manual_airborne.as_mut() {
                        airborne.owner = owner.generation;
                        airborne.epoch = owner.movement_epoch;
                    }
                    self.state.manual_airborne_intent = None;
                }
                if committed {
                    self.publish_local_ownership();
                }
                let movement_stopped = committed && self.send_movement_stop();
                tracing::info!(lane=?self.state.lane, committed, generation=?owner.generation, movement_epoch=?owner.movement_epoch, "bot ownership command applied: OFF");
                if !movement_stopped {
                    tracing::warn!(lane=?self.state.lane, "bot ownership is Manual, but the movement stop could not be queued");
                }
                if committed {
                    self.publish_ownership().await;
                }
                if let Some(reply) = reply {
                    let _ = reply.send(BotOffOutcome {
                        manual_committed: committed,
                        stop_queued: movement_stopped,
                    });
                }
                false
            }
            SessionMessage::Tick(now) => {
                if self.worker_ready()
                    && !self.supervisor_tx.is_closed()
                    && !self.state.world_transfer_held
                    && self.state.player.should_resume(now)
                    && self.state.upstream_connected
                    && !self.manual_airborne_blocks(now)
                {
                    let ticket = {
                        let _movement_guard = self.lock_movement_gate().await;
                        let ticket = self.state.ownership.begin(ControlMode::Bot);
                        self.publish_local_ownership();
                        ticket
                    };
                    match self.finish_bot_handoff(ticket, now).await {
                        Ok(true) => {
                            let owner = self.state.ownership.snapshot();
                            tracing::info!(lane=?self.state.lane, generation=?owner.generation, movement_epoch=?owner.movement_epoch, "player idle window elapsed; bot ownership resumed");
                            self.diagnostics.record(
                                DiagnosticStream::ProxyMovement,
                                self.state.lane,
                                "bot_movement_resumed",
                                serde_json::json!({
                                    "generation": owner.generation.get(),
                                    "movement_epoch": owner.movement_epoch.get(),
                                }),
                            );
                            self.publish_ownership().await;
                        }
                        Ok(false) => {
                            tracing::warn!(lane=?self.state.lane, "player idle window elapsed; bot resume transition became stale");
                        }
                        Err(error) => {
                            tracing::warn!(lane=?self.state.lane, %error, "player idle window elapsed; bot resume request failed");
                            self.publish_ownership().await;
                        }
                    }
                }
                false
            }
            SessionMessage::UpstreamConnected(value) => {
                let _movement_guard = self.lock_movement_gate().await;
                if !value && writer.is_none_or(|writer| !self.writer_sessions.revoke(writer)) {
                    return false;
                }
                let changed = self.state.upstream_connected != value;
                self.state.upstream_connected = value;
                if !value {
                    self.state.world_authoritative = false;
                    self.state.world_transfer_held = false;
                    self.clear_manual_holds();
                    self.state.observed_character = None;
                    self.state.observed_player_map = None;
                }
                if !value && changed {
                    self.state.ownership.fence_movement();
                    self.world_generation = self.world_generation.wrapping_add(1).max(1);
                    self.publish_ownership().await;
                }
                self.publish_session_state().await;
                if changed {
                    self.diagnostics.record(
                        DiagnosticStream::ProxySession,
                        self.state.lane,
                        "upstream_connection_changed",
                        serde_json::json!({
                            "connected": value,
                        }),
                    );
                }
                false
            }
            SessionMessage::WorldAuthoritative(value) => {
                let changed = self.state.world_authoritative != value;
                self.state.world_authoritative = value;
                if !value {
                    self.state.player.clear_cast_holds();
                }
                self.publish_session_state().await;
                tracing::info!(lane=?self.state.lane, connected=self.state.upstream_connected, in_world=value, "configured world authority state changed");
                if changed {
                    self.diagnostics.record(
                        DiagnosticStream::ProxySession,
                        self.state.lane,
                        "world_authority_changed",
                        serde_json::json!({
                            "connected": self.state.upstream_connected,
                            "in_world": value,
                        }),
                    );
                }
                false
            }
            SessionMessage::WorldTransferReady { world } => {
                if self.state.world_transfer_held && world == self.world_generation {
                    self.state.world_transfer_held = false;
                    self.publish_ownership().await;
                }
                false
            }
            SessionMessage::HeadlessReady {
                character_guid,
                default_mission,
                committed,
            } => {
                // This is automatic recovery, never a replacement for the explicit
                // .bot on command. A successful headless handoff needs no player.
                let allowed = self.worker_ready()
                    && self.state.player.count() == 0
                    && self.state.upstream_connected
                    && self.state.world_authoritative;
                if allowed {
                    self.send_worker(ProxyToWorker::DefaultHeadlessMission {
                        character_guid,
                        mission_id: default_mission,
                    })
                    .await;
                }
                let enabled = allowed && self.enable_bot_control(false).await;
                let _ = committed.send(enabled);
                false
            }
            SessionMessage::WorldTransition {
                hold_for_server,
                committed,
            } => {
                self.state.world_transfer_held |= hold_for_server;
                self.state.observed_player_map = None;
                self.clear_manual_holds();
                let _movement_guard = self.lock_movement_gate().await;
                self.state.ownership.fence_movement();
                self.world_generation = self.world_generation.wrapping_add(1).max(1);
                let epoch = self.state.ownership.snapshot().movement_epoch;
                self.publish_ownership().await;
                let _ = committed.send((epoch, self.world_generation));
                false
            }
            SessionMessage::MovementPrediction {
                world,
                mut prediction,
                fall_land,
                player_sequence,
            } => {
                // This typed receipt is minted only here after ordered actual
                // writes, never accepted from an incoming prediction.
                if matches!(
                    &prediction.observation,
                    ProtocolObservation::ManualFallLandWritten { .. }
                ) {
                    return false;
                }
                let current = self.state.ownership.snapshot();
                let permitted = match prediction.source {
                    MovementProvenance::BotPrediction => current.permits(ClientKind::Bot),
                    MovementProvenance::PlayerPrediction => current.permits(ClientKind::Player),
                    MovementProvenance::ProxyPrediction => !current.transitioning(),
                    _ => false,
                };
                if permitted
                    && prediction.owner == current.generation
                    && prediction.epoch == current.movement_epoch
                    && world == self.world_generation
                    && !self.state.world_transfer_held
                    && prediction.position().is_some()
                {
                    let write = writer
                        .zip(player_sequence)
                        .filter(|(_, sequence)| *sequence != 0);
                    if prediction.source == MovementProvenance::PlayerPrediction
                        && let Some((writer, sequence)) = write
                        && self.state.manual_airborne.is_some_and(|hold| {
                            hold.sample.world == world
                                && hold.sample.mover == prediction.mover
                                && hold.owner == prediction.owner
                                && hold.epoch == prediction.epoch
                                && hold.written.is_some_and(|(old_writer, old_sequence, _)| {
                                    old_writer == writer && sequence <= old_sequence
                                })
                        })
                    {
                        return false;
                    }
                    if self.observe_manual_airborne_prediction(world, &prediction, fall_land, write)
                        && let ProtocolObservation::PlayerPosition {
                            position,
                            moving,
                            flags,
                            client_time,
                        } = prediction.observation
                    {
                        prediction.observation = ProtocolObservation::ManualFallLandWritten {
                            position,
                            moving,
                            flags,
                            client_time,
                        };
                    }
                    self.send_worker(ProxyToWorker::observation(
                        ProtocolObservation::MovementPrediction(Box::new(prediction)),
                    ))
                    .await;
                }
                false
            }
            SessionMessage::LootSemantic(event) => {
                if writer.is_some_and(|writer| writer.0 == event.key.writer)
                    && event.key.account == self.state.account
                    && event.key.lane == self.state.lane
                    && Some(event.key.worker) == self.state.worker
                    && let Some(output) = &self.worker_tx
                    && output.try_send(ProxyToWorker::LootSemantic(event)).is_err()
                {
                    tracing::warn!(lane=?self.state.lane, action=?event.key.action, "exact loot semantic event could not be queued");
                }
                false
            }
            SessionMessage::TrainerAdmission(event) => {
                let owner = self.state.ownership.snapshot();
                if writer.is_some_and(|writer| writer.0 == event.key.writer)
                    && event.key.account == self.state.account
                    && event.key.lane == self.state.lane
                    && Some(event.key.worker) == self.state.worker
                    && event.key.world == self.world_generation
                    && event.key.owner == owner.generation
                    && event.key.epoch == owner.movement_epoch
                    && let Some(output) = &self.worker_tx
                    && output
                        .try_send(ProxyToWorker::TrainerAdmission(event))
                        .is_err()
                {
                    tracing::warn!(lane=?self.state.lane,action=?event.key.action,"exact trainer writer evidence unavailable; retain uncertainty");
                }
                false
            }
            SessionMessage::Observation(observation) => {
                self.observe_manual_airborne_server(&observation);
                self.send_worker(ProxyToWorker::observation(observation))
                    .await;
                false
            }
            SessionMessage::ForgetReconnectMemory { committed } => {
                if self
                    .state
                    .pending_forget
                    .as_ref()
                    .is_some_and(|(_, reply)| !reply.is_closed())
                {
                    let _ = committed.send(wow_control_proto::MemoryForgetOutcome::NotConfirmed);
                    return false;
                }
                self.state.forget_sequence = self.state.forget_sequence.wrapping_add(1).max(1);
                let request = wow_domain::RequestId(self.state.forget_sequence);
                if self.worker_tx.as_ref().is_some_and(|worker| {
                    worker
                        .try_send(ProxyToWorker::ForgetReconnectMemory(request))
                        .is_ok()
                }) {
                    self.state.pending_forget = Some((request, committed));
                } else {
                    let _ = committed.send(wow_control_proto::MemoryForgetOutcome::NotConfirmed);
                }
                false
            }
            SessionMessage::Shutdown => true,
        };
        let scope = self.admission_scope();
        let changes = self.admission_receipts.reap(scope, Instant::now());
        self.record_admission_changes(changes);
        finished
    }

    fn clear_manual_holds(&mut self) {
        self.state.player.clear_cast_holds();
        self.state.manual_airborne = None;
        self.state.manual_airborne_intent = None;
    }

    fn manual_airborne_blocks(&mut self, now: Instant) -> bool {
        const MANUAL_AIRBORNE_DIAGNOSE_AFTER: std::time::Duration =
            std::time::Duration::from_secs(10);
        let owner = self.state.ownership.snapshot();
        for hold in [
            &mut self.state.manual_airborne,
            &mut self.state.manual_airborne_intent,
        ] {
            if hold.is_some_and(|hold| {
                hold.sample.world != self.world_generation
                    || hold.owner != owner.generation
                    || hold.epoch != owner.movement_epoch
            }) {
                *hold = None;
            }
            if let Some(current) = hold.as_mut() {
                let elapsed = now.saturating_duration_since(current.started);
                if !current.diagnosed && elapsed >= MANUAL_AIRBORNE_DIAGNOSE_AFTER {
                    current.diagnosed = true;
                    tracing::warn!(lane=?self.state.lane, mover=?current.sample.mover, map=current.sample.map, world=current.sample.world, "manual airborne handoff remains blocked; awaiting actual landing or current write outcome");
                }
            }
        }
        self.state.manual_airborne.is_some() || self.state.manual_airborne_intent.is_some()
    }

    fn observe_manual_airborne_prediction(
        &mut self,
        world: u64,
        prediction: &LocalMovementPrediction,
        fall_land: bool,
        write: Option<(WriterSessionId, u64)>,
    ) -> bool {
        use wow_state::position::{has_ground_falling_flag, movement_time_is_newer};
        if prediction.source != MovementProvenance::PlayerPrediction
            || self
                .state
                .observed_character
                .is_some_and(|character| character != prediction.mover)
        {
            return false;
        }
        let ProtocolObservation::PlayerPosition {
            position,
            flags,
            client_time,
            ..
        } = &prediction.observation
        else {
            return false;
        };
        let sample = ManualAirborneSample {
            mover: prediction.mover,
            map: position.map,
            client_time: *client_time,
            world,
        };
        if self.state.manual_airborne_intent.is_some_and(|pending| {
            pending.sample == sample
                && pending.owner == prediction.owner
                && pending.epoch == prediction.epoch
        }) {
            self.state.manual_airborne_intent = None;
        }
        let same_scope = |hold: ManualAirborneHold| {
            hold.sample.world == world
                && hold.sample.mover == prediction.mover
                && hold.sample.map == position.map
                && hold.owner == prediction.owner
                && hold.epoch == prediction.epoch
        };
        if has_ground_falling_flag(*flags) {
            if self
                .state
                .manual_airborne
                .is_some_and(|hold| !same_scope(hold))
            {
                return false;
            }
            let old = self.state.manual_airborne.filter(|hold| same_scope(*hold));
            if old.is_none_or(|hold| movement_time_is_newer(*client_time, hold.sample.client_time))
            {
                self.state.manual_airborne = Some(ManualAirborneHold {
                    sample,
                    owner: prediction.owner,
                    epoch: prediction.epoch,
                    started: old.map_or_else(Instant::now, |hold| hold.started),
                    diagnosed: old.is_some_and(|hold| hold.diagnosed),
                    written: write.map(|(writer, sequence)| (writer, sequence, true)),
                });
            } else if let Some(hold) = self.state.manual_airborne.as_mut()
                && *client_time == hold.sample.client_time
                && let Some((writer, sequence)) = write
                && hold
                    .written
                    .is_some_and(|(old, previous, _)| old == writer && sequence > previous)
            {
                hold.written = Some((writer, sequence, true));
            }
        } else if fall_land
            && self.state.manual_airborne.is_some_and(|hold| {
                same_scope(hold)
                    && (movement_time_is_newer(*client_time, hold.sample.client_time)
                        || (*client_time == hold.sample.client_time
                            && self.state.observed_character == Some(prediction.mover)
                            && self.state.observed_player_map == Some(position.map)
                            && write.is_some_and(|(writer, sequence)| {
                                hold.written.is_some_and(|(old, previous, falling)| {
                                    falling && old == writer && sequence > previous
                                })
                            })))
            })
        {
            let equal = self
                .state
                .manual_airborne
                .is_some_and(|hold| hold.sample.client_time == *client_time);
            self.state.manual_airborne = None;
            // Landing is passive; it cannot take control or arm a manual-off window.
            if self.state.player.idle_resume_armed
                && self.state.ownership.snapshot().permits(ClientKind::Player)
            {
                self.state.player.moved(Instant::now());
            }
            return equal;
        } else if !fall_land
            && let Some(hold) = self.state.manual_airborne.as_mut()
            && same_scope(*hold)
            && movement_time_is_newer(*client_time, hold.sample.client_time)
        {
            // An ordinary accepted ground prediction raises the timestamp
            // fence, but is not evidence of an actual FallLand.
            hold.sample.client_time = *client_time;
            hold.written = write.map(|(writer, sequence)| (writer, sequence, false));
        }
        // Every later actual written sample in the same scope fences out
        // reordered receipts, even when its client tick is stale. It never
        // changes the canonical falling timestamp on stale/equal feedback.
        if let Some(hold) = self.state.manual_airborne.as_mut()
            && same_scope(*hold)
            && let Some((writer, sequence)) = write
            && let Some((old, previous, falling)) = hold.written
            && old == writer
            && sequence > previous
        {
            hold.written = Some((writer, sequence, falling));
        }
        false
    }

    fn observe_manual_airborne_server(&mut self, observation: &ProtocolObservation) {
        use wow_state::position::{has_ground_falling_flag, movement_time_is_newer};
        match observation {
            ProtocolObservation::EnteredWorld {
                character_guid,
                position,
            } => {
                self.clear_manual_holds();
                self.state.observed_character = Some(wow_domain::EntityId(*character_guid));
                self.state.observed_player_map = position.map(|pose| pose.map);
            }
            ProtocolObservation::WorldChanged {
                character_guid,
                position,
            } => {
                self.clear_manual_holds();
                self.state.observed_character = Some(wow_domain::EntityId(*character_guid));
                self.state.observed_player_map = Some(position.map);
            }
            ProtocolObservation::LeftWorld => {
                self.clear_manual_holds();
                self.state.observed_character = None;
                self.state.observed_player_map = None;
            }
            ProtocolObservation::PlayerPosition {
                position,
                flags,
                client_time,
                ..
            } => {
                if self.state.observed_character.is_some() {
                    self.state.observed_player_map = Some(position.map);
                }
                let owner = self.state.ownership.snapshot();
                if let Some(hold) = self.state.manual_airborne.as_mut()
                    && hold.sample.world == self.world_generation
                    && Some(hold.sample.mover) == self.state.observed_character
                    && hold.sample.map == position.map
                    && hold.owner == owner.generation
                    && hold.epoch == owner.movement_epoch
                    && *client_time == hold.sample.client_time
                {
                    // A same-tick server correction defeats local landing
                    // order evidence, even if the normal server hold gate
                    // still needs a newer tick.
                    hold.written = None;
                }
                let matches = |hold: ManualAirborneHold| {
                    hold.sample.world == self.world_generation
                        && Some(hold.sample.mover) == self.state.observed_character
                        && hold.sample.map == position.map
                        && hold.owner == owner.generation
                        && hold.epoch == owner.movement_epoch
                        && movement_time_is_newer(*client_time, hold.sample.client_time)
                };
                if !has_ground_falling_flag(*flags) {
                    if self.state.manual_airborne.is_some_and(matches) {
                        self.state.manual_airborne = None;
                    }
                    if self.state.manual_airborne_intent.is_some_and(matches) {
                        self.state.manual_airborne_intent = None;
                    }
                } else if owner.permits(ClientKind::Player)
                    && let Some(mover) = self.state.observed_character
                    && self.state.manual_airborne.is_none_or(matches)
                {
                    let old = self.state.manual_airborne;
                    self.state.manual_airborne = Some(ManualAirborneHold {
                        sample: ManualAirborneSample {
                            mover,
                            map: position.map,
                            client_time: *client_time,
                            world: self.world_generation,
                        },
                        owner: owner.generation,
                        epoch: owner.movement_epoch,
                        started: old.map_or_else(Instant::now, |hold| hold.started),
                        diagnosed: old.is_some_and(|hold| hold.diagnosed),
                        written: None,
                    });
                }
            }
            _ => {}
        }
    }

    async fn enable_bot_control(&mut self, explicit: bool) -> bool {
        if !self.worker_ready()
            || (!explicit && self.state.player.operator_manual_off)
            || (!explicit && self.manual_airborne_blocks(Instant::now()))
        {
            return false;
        }
        if explicit {
            self.clear_manual_holds();
        }
        let (ticket, wire_before) = {
            let _movement_guard = self.lock_movement_gate().await;
            if !self.worker_ready() {
                return false;
            }
            if explicit {
                self.state.player.bot_on();
            }
            let ticket = self.state.ownership.begin(ControlMode::Bot);
            let wire = self.publish_local_ownership();
            (ticket, wire)
        };
        self.send_worker(ProxyToWorker::OwnershipChanged(wire_before))
            .await;
        let committed = match self.finish_bot_handoff(ticket, Instant::now()).await {
            Ok(committed) => committed,
            Err(error) => {
                tracing::warn!(lane=?self.state.lane, %error, "bot ownership enable failed");
                false
            }
        };
        let owner = self.state.ownership.snapshot();
        tracing::info!(lane=?self.state.lane, committed, explicit, generation=?owner.generation, movement_epoch=?owner.movement_epoch, "bot ownership enable requested");
        self.publish_ownership().await;
        committed
    }

    /// Finish either an explicit enable or idle resume only after the existing
    /// supervisor pause-clear delivery succeeds. Never hold the movement gate
    /// across supervisor channel I/O so manual movement writes are not stalled.
    async fn finish_bot_handoff(
        &mut self,
        ticket: crate::ownership::TransitionTicket,
        _now: Instant,
    ) -> Result<bool, String> {
        // Never release player control for a superseded, duplicate, or wrong-target ticket.
        if ticket.target != ControlMode::Bot || !self.state.ownership.is_current(ticket) {
            return Ok(false);
        }
        let result = if self.worker_ready() && self.state.upstream_connected {
            self.update_player_pause(false).await
        } else {
            Err("upstream unavailable".into())
        };
        let _movement_guard = self.lock_movement_gate().await;
        let outcome = match result {
            Ok(()) if self.worker_ready() => {
                let committed = self.state.ownership.commit(ticket);
                if committed {
                    self.state.player.resumed();
                }
                Ok(committed)
            }
            Ok(()) => {
                self.state.ownership.fail(ticket);
                Ok(false)
            }
            Err(error) => {
                self.state.ownership.fail(ticket);
                Err(error)
            }
        };
        self.publish_local_ownership();
        outcome
    }

    async fn attach_player(&mut self, connection: u64) -> bool {
        self.state.player.attach(connection);
        if !self.state.player.is_current(connection) {
            self.state.player.detach(connection);
            return false;
        }
        let paused = self.update_player_pause(true).await.is_ok();
        let (wire, movement_stopped) = if paused {
            let _movement_guard = self.lock_movement_gate().await;
            self.state.player.enter_attended_manual();
            self.state.ownership.player_attached_manual_off();
            let wire = self.publish_local_ownership();
            let stopped = self.send_movement_stop();
            (Some(wire), stopped)
        } else {
            self.state.player.detach(connection);
            (None, false)
        };
        if let Some(wire) = wire {
            self.send_worker(ProxyToWorker::OwnershipChanged(wire))
                .await;
        }
        self.diagnostics.record(
            DiagnosticStream::ProxySession,
            self.state.lane,
            "player_attached",
            serde_json::json!({
                "pause_committed": paused,
                "movement_stop_queued": movement_stopped,
                "control_mode": "manual_off",
            }),
        );
        if paused && !movement_stopped {
            tracing::warn!(lane=?self.state.lane, "player login disabled the bot, but the movement stop could not be queued");
        }
        paused
    }

    fn try_enqueue_dispatch(&self, dispatch: GameplayDispatch) -> Result<(), &'static str> {
        // The bridge drains this bounded queue, but waits for this actor when
        // the player takes control. Waiting for capacity here can deadlock the
        // handoff. Reject excess work rather than making human input wait.
        self.upstream_tx
            .try_send(dispatch)
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => "upstream dispatch queue full",
                mpsc::error::TrySendError::Closed(_) => "upstream closed",
            })
    }

    fn send_movement_stop(&self) -> bool {
        if !self.state.world_authoritative || self.state.world_transfer_held {
            return false;
        }
        let Some(dispatch) = self
            .state
            .observed_character
            .zip(self.state.observed_player_map)
            .and_then(|(player, map)| {
                GameplayDispatch::proxy_handoff_stop(
                    self.manual_input_revision
                        .stamp(self.state.ownership.snapshot()),
                    self.world_generation,
                    player,
                    map,
                )
            })
        else {
            return false;
        };
        self.try_enqueue_dispatch(dispatch).is_ok()
    }

    async fn handle_worker(&mut self, msg: WorkerToProxy) -> bool {
        match msg {
            WorkerToProxy::Action(action) => {
                let id = action.id();
                let owner = self.state.ownership.snapshot();
                let writer = self.writer_sessions.current();
                let allowed = if writer.is_none() {
                    Err("upstream writer is unavailable".into())
                } else if !self.worker_ready() {
                    Err("worker generation is not ready".into())
                } else if self.state.world_transfer_held {
                    Err("waiting for authoritative server transfer".into())
                } else {
                    self.state.worker.map_or_else(
                        || Err("worker is disabled".to_owned()),
                        |worker| {
                            authorize(&action, worker, owner).map_err(|error| format!("{error:?}"))
                        },
                    )
                };
                let mut loot_admission = None;
                let result = match allowed {
                    Ok(()) => {
                        let submitted_stamp = action.stamp();
                        let loot_request =
                            wow_control_proto::physical_loot_request(action.command());
                        let movement_epoch = submitted_stamp.movement;
                        let sequence = self.next_movement_sequence();
                        let writer = writer.expect("writer checked before admission");
                        let identity = AdmissionIdentity {
                            scope: AdmissionScope {
                                account: self.state.account,
                                lane: self.state.lane,
                                worker: action.stamp().worker,
                                writer,
                                world: self.world_generation,
                                owner: owner.generation,
                                epoch: movement_epoch,
                            },
                            action: id,
                            sequence,
                        };
                        let changes = self.admission_receipts.prepare(identity, Instant::now());
                        self.record_admission_changes(changes);
                        let trainer_key = match action.command() {
                            GameplayCommand::TrainerBuy { trainer, spell } => {
                                Some(identity.trainer_key(*trainer, *spell))
                            }
                            _ => None,
                        };
                        let dispatch = GameplayDispatch::BotAction {
                            writer,
                            admission: Some(Box::new(identity)),
                            owned_stop_scope: action.owned_stop_scope(),
                            command: action.into_command(),
                            action_id: Some(id),
                            generation: owner.generation,
                            movement_epoch,
                            sequence,
                            world_generation: self.world_generation,
                        };
                        let result = match self.try_enqueue_dispatch(dispatch) {
                            Ok(()) => {
                                // The exact immutable admission identity comes from
                                // the actor's real dispatch, never a local worker
                                // prediction or the later relay's current scope.
                                loot_admission = loot_request.map(|(target, kind)| {
                                    wow_control_proto::LootQueueBinding {
                                        key: identity.loot_key(target, kind),
                                        submitted_stamp,
                                    }
                                });
                                ActionTransportResult::Accepted
                            }
                            Err(reason) => ActionTransportResult::Rejected {
                                reason: reason.into(),
                            },
                        };
                        let changes =
                            self.admission_receipts
                                .record_queue(identity, &result, Instant::now());
                        if let Some(key) = trainer_key {
                            use wow_control_proto::TrainerAdmissionPhase as Phase;
                            let phase=if matches!(result,ActionTransportResult::Accepted) {
                                Some(Phase::Queued)
                            } else if changes.iter().any(|record|record.identity==identity &&
                                matches!(record.state,super::admission_receipts::AdmissionState::RejectedBeforeQueue(_))) {
                                Some(Phase::RejectedBeforeQueue)
                            } else {None};
                            if let Some(phase) = phase {
                                // Actor processes this queue binding before
                                // the relay's terminal event on the same actor.
                                self.send_worker(ProxyToWorker::TrainerAdmission(
                                    wow_control_proto::TrainerAdmissionEvent { key, phase },
                                ))
                                .await;
                            }
                        }
                        self.record_admission_changes(changes);
                        result
                    }
                    Err(error) => ActionTransportResult::Rejected { reason: error },
                };
                self.diagnostics.record(
                    DiagnosticStream::ProxySession,
                    self.state.lane,
                    "worker_action_transport",
                    serde_json::json!({
                        "action_id": id.get(),
                        "accepted": matches!(result, ActionTransportResult::Accepted),
                    }),
                );
                self.send_worker(ProxyToWorker::ActionResult {
                    action: id,
                    result,
                    loot_admission,
                })
                .await;
                false
            }
            WorkerToProxy::QuerySession => {
                self.publish_session_state().await;
                false
            }
            WorkerToProxy::ShutdownAck => true,
            WorkerToProxy::Ready => false,
            WorkerToProxy::ReconnectMemoryForgotten(request, outcome) => {
                if self
                    .state
                    .pending_forget
                    .as_ref()
                    .is_some_and(|(pending, _)| *pending == request)
                    && let Some((_, committed)) = self.state.pending_forget.take()
                {
                    let _ = committed.send(outcome);
                }
                false
            }
            WorkerToProxy::Movement {
                movement,
                epoch,
                destination,
            } => {
                let owner = self.state.ownership.snapshot();
                let sequence_is_fresh =
                    self.last_worker_movement_sequence
                        .is_none_or(|(worker, previous)| {
                            Some(worker) != self.state.worker || movement.get() > previous
                        });
                let rejection_reason = self
                    .worker_movement_rejection(owner, epoch, destination.is_finite())
                    .or_else(|| {
                        (!sequence_is_fresh).then_some("movement sequence is stale or duplicated")
                    });
                let rejection_reason = rejection_reason.or_else(|| {
                    // Keep the high-water mark even when queue admission fails;
                    // an older request must never become fresh through overload.
                    if let Some(worker) = self.state.worker {
                        self.last_worker_movement_sequence = Some((worker, movement.get()));
                    }
                    let sequence = self.next_movement_sequence();
                    let Some(writer) = self.writer_sessions.current() else {
                        return Some("upstream writer is unavailable");
                    };
                    self.try_enqueue_dispatch(GameplayDispatch::BotAction {
                        writer,
                        admission: None,
                        command: GameplayCommand::MoveTo(destination),
                        action_id: None,
                        owned_stop_scope: None,
                        generation: owner.generation,
                        movement_epoch: owner.movement_epoch,
                        sequence,
                        world_generation: self.world_generation,
                    })
                    .err()
                });
                let accepted = rejection_reason.is_none();
                self.diagnostics.record(
                    DiagnosticStream::ProxyMovement,
                    self.state.lane,
                    "bot_movement_command",
                    serde_json::json!({
                        "source": "bot",
                        "sequence": movement.get(),
                        "ownership_generation": owner.generation.get(),
                        "movement_epoch": epoch.get(),
                        "world_generation": self.world_generation,
                        "accepted": accepted,
                        "reason": rejection_reason,
                    }),
                );
                false
            }
            WorkerToProxy::StopMovement { movement, epoch } => {
                let owner = self.state.ownership.snapshot();
                let sequence_is_fresh =
                    self.last_worker_movement_sequence
                        .is_none_or(|(worker, previous)| {
                            Some(worker) != self.state.worker || movement.get() > previous
                        });
                let rejection_reason =
                    self.worker_movement_rejection(owner, epoch, true)
                        .or_else(|| {
                            (!sequence_is_fresh)
                                .then_some("movement sequence is stale or duplicated")
                        });
                let rejection_reason = rejection_reason.or_else(|| {
                    // Keep the high-water mark even when queue admission fails;
                    // an older request must never become fresh through overload.
                    if let Some(worker) = self.state.worker {
                        self.last_worker_movement_sequence = Some((worker, movement.get()));
                    }
                    let sequence = self.next_movement_sequence();
                    let Some(writer) = self.writer_sessions.current() else {
                        return Some("upstream writer is unavailable");
                    };
                    self.try_enqueue_dispatch(GameplayDispatch::BotAction {
                        writer,
                        admission: None,
                        command: GameplayCommand::StopMovement,
                        action_id: None,
                        owned_stop_scope: None,
                        generation: owner.generation,
                        movement_epoch: owner.movement_epoch,
                        sequence,
                        world_generation: self.world_generation,
                    })
                    .err()
                });
                let accepted = rejection_reason.is_none();
                self.diagnostics.record(
                    DiagnosticStream::ProxyMovement,
                    self.state.lane,
                    "bot_stop_movement_command",
                    serde_json::json!({
                        "source": "bot",
                        "sequence": movement.get(),
                        "ownership_generation": owner.generation.get(),
                        "movement_epoch": epoch.get(),
                        "world_generation": self.world_generation,
                        "accepted": accepted,
                        "reason": rejection_reason,
                    }),
                );
                false
            }
        }
    }

    fn worker_movement_rejection(
        &self,
        owner: crate::ownership::OwnershipSnapshot,
        epoch: MovementEpoch,
        destination_is_finite: bool,
    ) -> Option<&'static str> {
        if self.writer_sessions.current().is_none() {
            Some("upstream writer is unavailable")
        } else if !self.worker_ready() {
            Some("worker generation is not ready")
        } else if self.state.world_transfer_held {
            Some("waiting for authoritative server transfer")
        } else {
            bot_movement_rejection_reason(owner, epoch, destination_is_finite)
        }
    }

    async fn update_player_pause(&self, paused: bool) -> Result<(), String> {
        if !self.state.worker_running {
            return Ok(());
        }
        self.supervisor_tx
            .send(SupervisorCommand::UpdatePause {
                lane: self.state.lane,
                set: if paused {
                    PauseReasons::PLAYER_CONTROL
                } else {
                    PauseReasons::empty()
                },
                clear: if paused {
                    PauseReasons::empty()
                } else {
                    PauseReasons::PLAYER_CONTROL
                },
            })
            .await
            .map_err(|_| "supervisor unavailable".into())
    }

    async fn publish_session_state(&self) {
        self.diagnostics.record(
            DiagnosticStream::ProxySession,
            self.state.lane,
            "session_state_published",
            serde_json::json!({
                "connected": self.state.upstream_connected,
                "in_world": self.state.world_authoritative,
            }),
        );
        self.send_worker(ProxyToWorker::SessionState {
            connected: self.state.upstream_connected,
            in_world: self.state.world_authoritative,
        })
        .await;
    }

    fn publish_local_ownership(&self) -> WireOwnership {
        let owner = self.state.ownership.snapshot();
        // The wire reports committed permission, not the requested owner
        // while a handoff ticket is still in progress.
        let bot_allowed = owner.permits(ClientKind::Bot) && !self.state.world_transfer_held;
        self.ownership_state
            .send_replace(self.manual_input_revision.stamp(owner));
        self.assistance_armed
            .send_replace(owner.bot_assistance_armed());
        self.diagnostics.record(
            DiagnosticStream::ProxyMovement,
            self.state.lane,
            "ownership_published",
            serde_json::json!({
                "generation": owner.generation.get(),
                "movement_epoch": owner.movement_epoch.get(),
                "bot_allowed": bot_allowed,
                "player_present": owner.player_present(),
            }),
        );
        WireOwnership {
            generation: owner.generation,
            movement_epoch: owner.movement_epoch,
            player_present: owner.player_present(),
            bot_allowed,
            world_transfer_held: self.state.world_transfer_held,
        }
    }

    async fn publish_ownership(&self) {
        self.send_worker(ProxyToWorker::OwnershipChanged(
            self.publish_local_ownership(),
        ))
        .await;
    }

    async fn send_worker(&self, message: ProxyToWorker) {
        if let Some(worker_tx) = &self.worker_tx {
            let _ = worker_tx.send(message).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use wow_domain::{AccountId, LaneId, MovementId, Vec3, WorkerGeneration};

    fn physical_loot_registry_lease() -> PhysicalLootLease {
        PhysicalLootLease {
            target: wow_domain::EntityId(42),
            kind: wow_control_proto::PhysicalLootKind::Direct,
            action: Some(ActionId(91)),
            sequence: Some(1),
            action_worker: Some(wow_domain::WorkerGeneration(1)),
            owner: OwnershipGeneration(2),
            epoch: MovementEpoch(3),
            world: 8,
            response_seen: false,
            opened: false,
            release_written: false,
            release_ambiguous: false,
            quarantined: false,
            authority_retired: false,
            manual_ambiguous: false,
        }
    }

    #[test]
    fn physical_loot_registry_exact_current_writer_and_end_are_monotonic() {
        let registry = WriterSessions::default();
        let a = registry.allocate().unwrap();
        let b = registry.allocate().unwrap();
        let account = wow_domain::AccountId(1);
        let lane = wow_domain::LaneId(1);
        let worker = wow_domain::WorkerGeneration(1);
        assert!(registry.register(a, None));
        let registered = registry
            .pending_physical_loot(account, lane, worker)
            .expect("actual active writer empty snapshot");
        assert!(registered.active && registered.lease.is_none() && registered.writer == a.0);
        let mut lease = physical_loot_registry_lease();
        assert!(registry.update_physical_loot(a, Some(lease)));
        let written = registry
            .pending_physical_loot(account, lane, worker)
            .unwrap();
        assert!(written.revision > registered.revision && written.lease == Some(lease));
        lease.authority_retired = true;
        assert!(registry.update_physical_loot(a, Some(lease)));
        let retired = registry
            .pending_physical_loot(account, lane, worker)
            .unwrap();
        assert!(retired.revision > written.revision && retired.lease == Some(lease));
        assert!(registry.register(b, None));
        let replacement = registry
            .pending_physical_loot(account, lane, worker)
            .unwrap();
        assert!(replacement.active && replacement.writer == b.0 && replacement.lease.is_none());
        assert!(replacement.revision > retired.revision);
        assert!(!registry.update_physical_loot(a, Some(lease)));
        assert!(!registry.revoke(a));
        assert_eq!(
            registry.pending_physical_loot(account, lane, worker),
            Some(replacement)
        );
        assert!(registry.revoke(b));
        let ended = registry
            .pending_physical_loot(account, lane, worker)
            .unwrap();
        assert!(
            !ended.active
                && ended.writer == b.0
                && ended.lease.is_none()
                && ended.revision > replacement.revision
        );
    }

    #[test]
    fn physical_loot_registry_full_output_retries_only_latest_and_isolates_lanes() {
        let registry = WriterSessions::default();
        let other = WriterSessions::default();
        let writer = registry.allocate().unwrap();
        let other_writer = other.allocate().unwrap();
        assert!(registry.register(writer, None));
        assert!(other.register(other_writer, None));
        let account = wow_domain::AccountId(1);
        let lane = wow_domain::LaneId(1);
        let worker = wow_domain::WorkerGeneration(1);
        let (tx, mut rx) = mpsc::channel(1);
        let (other_tx, mut other_rx) = mpsc::channel(1);
        tx.try_send(ProxyToWorker::Shutdown).unwrap();
        let lease = physical_loot_registry_lease();
        assert!(registry.update_physical_loot(writer, Some(lease)));
        assert!(!registry.publish_physical_loot(account, lane, worker, &tx));
        let latest = PhysicalLootLease {
            opened: true,
            response_seen: true,
            ..lease
        };
        assert!(registry.update_physical_loot(writer, Some(latest)));
        assert!(other.publish_physical_loot(
            wow_domain::AccountId(2),
            wow_domain::LaneId(2),
            worker,
            &other_tx
        ));
        assert!(
            matches!(other_rx.try_recv(),Ok(ProxyToWorker::LootPhysicalState(value)) if value.lane==wow_domain::LaneId(2) && value.lease.is_none())
        );
        assert!(matches!(rx.try_recv(), Ok(ProxyToWorker::Shutdown)));
        assert!(registry.publish_physical_loot(account, lane, worker, &tx));
        assert!(
            matches!(rx.try_recv(),Ok(ProxyToWorker::LootPhysicalState(value)) if value.lease==Some(latest))
        );
        assert!(!registry.publish_physical_loot(account, lane, worker, &tx));
        assert!(!other.publish_physical_loot(
            wow_domain::AccountId(2),
            wow_domain::LaneId(2),
            worker,
            &other_tx
        ));
    }

    fn test_writer_sessions() -> WriterSessions {
        let sessions = WriterSessions::default();
        let writer = sessions.allocate().unwrap();
        assert!(sessions.register(writer, None));
        sessions
    }

    impl ConfiguredSessionActor {
        async fn handle_fixture(&mut self, msg: SessionMessage) -> bool {
            if msg.requires_writer() {
                if self.writer_sessions.current().is_none()
                    && matches!(msg, SessionMessage::UpstreamConnected(true))
                {
                    let writer = self.writer_sessions.allocate().unwrap();
                    let (committed, ack) = tokio::sync::oneshot::channel();
                    self.handle(SessionMessage::RegisterWriter { writer, committed })
                        .await;
                    ack.await.unwrap();
                }
                let writer = self
                    .writer_sessions
                    .current()
                    .expect("explicit test writer");
                self.handle(SessionMessage::Writer {
                    writer,
                    event: Box::new(msg),
                })
                .await
            } else {
                self.handle(msg).await
            }
        }
    }

    fn test_worker_lifecycle(
        worker: Option<WorkerGeneration>,
    ) -> tokio::sync::watch::Receiver<WorkerLifecycle> {
        tokio::sync::watch::channel(
            worker.map_or(WorkerLifecycle::Unavailable, WorkerLifecycle::Ready),
        )
        .1
    }

    fn test_diagnostics() -> DiagnosticLogger {
        DiagnosticLogger::new("test", Vec::new())
    }

    #[tokio::test]
    async fn local_movement_provenance_survives_actor_fences_and_server_delivery_order() {
        use wow_domain::{EntityId, WorldPosition};
        use wow_state::position::MovementProvenance;
        let (_, rx) = mpsc::channel(8);
        let (worker_tx, mut worker_rx) = mpsc::channel(8);
        let (upstream_tx, _upstream_rx) = mpsc::channel(8);
        let (supervisor_tx, _supervisor_rx) = mpsc::channel(8);
        let mut state =
            ConfiguredSessionState::new(AccountId(1), LaneId(1), Some(WorkerGeneration(1)));
        state.ownership.player_attached_manual_off();
        let (assistance_armed, _) = tokio::sync::watch::channel(false);
        let (ownership_state, _) = tokio::sync::watch::channel(state.ownership.snapshot());
        let owner = state.ownership.snapshot();
        let mut actor = ConfiguredSessionActor {
            worker_lifecycle: test_worker_lifecycle(state.worker),
            state,
            rx,
            worker_tx: Some(worker_tx),
            upstream_tx,
            supervisor_tx,
            diagnostics: test_diagnostics(),
            assistance_armed,
            ownership_state,
            movement_gate: Default::default(),
            manual_input_revision: ManualInputRevision::default(),
            writer_sessions: test_writer_sessions(),
            admission_receipts: ReceiptAdmissionLedger::default(),
            world_generation: 7,
            movement_sequence: 0,
            last_worker_movement_sequence: None,
        };
        let mover = EntityId(1);
        let position = WorldPosition {
            map: 1,
            point: Vec3::new(1., 2., 3.),
            orientation: 1.,
        };
        let observation = ProtocolObservation::PlayerPosition {
            position,
            moving: false,
            flags: 0,
            client_time: 10,
        };
        let prediction = LocalMovementPrediction {
            source: MovementProvenance::PlayerPrediction,
            owner: owner.generation,
            epoch: owner.movement_epoch,
            mover,
            client_time: 10,
            observation: observation.clone(),
        };
        actor
            .handle_fixture(SessionMessage::MovementPrediction {
                player_sequence: None,
                fall_land: false,
                world: 6,
                prediction: prediction.clone(),
            })
            .await;
        actor
            .handle_fixture(SessionMessage::MovementPrediction {
                player_sequence: None,
                fall_land: false,
                world: 7,
                prediction: LocalMovementPrediction {
                    epoch: owner.movement_epoch.next(),
                    ..prediction.clone()
                },
            })
            .await;
        actor
            .handle_fixture(SessionMessage::MovementPrediction {
                player_sequence: None,
                fall_land: false,
                world: 7,
                prediction: LocalMovementPrediction {
                    source: MovementProvenance::BotPrediction,
                    ..prediction.clone()
                },
            })
            .await;
        assert!(worker_rx.try_recv().is_err());
        actor
            .handle_fixture(SessionMessage::MovementPrediction {
                player_sequence: None,
                fall_land: false,
                world: 7,
                prediction,
            })
            .await;
        actor
            .handle_fixture(SessionMessage::Observation(observation))
            .await;
        assert!(
            matches!(worker_rx.try_recv(), Ok(ProxyToWorker::Observation(value)) if matches!(&*value, ProtocolObservation::MovementPrediction(pred) if pred.source == MovementProvenance::PlayerPrediction && pred.mover == mover && pred.client_time == 10))
        );
        assert!(
            matches!(worker_rx.try_recv(), Ok(ProxyToWorker::Observation(value)) if matches!(*value, ProtocolObservation::PlayerPosition { client_time: 10, .. }))
        );
        assert!(worker_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn reconnect_memory_forget_confirms_only_the_matching_worker_receipt() {
        let (_, rx) = mpsc::channel(8);
        let (worker_tx, mut worker_rx) = mpsc::channel(8);
        let (upstream_tx, mut upstream_rx) = mpsc::channel(8);
        let (supervisor_tx, _supervisor_rx) = mpsc::channel(8);
        let state = ConfiguredSessionState::new(AccountId(1), LaneId(1), Some(WorkerGeneration(1)));
        let (assistance_armed, _) = tokio::sync::watch::channel(false);
        let (ownership_state, _) = tokio::sync::watch::channel(state.ownership.snapshot());
        let mut actor = ConfiguredSessionActor {
            worker_lifecycle: test_worker_lifecycle(state.worker),
            state,
            rx,
            worker_tx: Some(worker_tx),
            upstream_tx,
            supervisor_tx,
            diagnostics: test_diagnostics(),
            assistance_armed,
            ownership_state,
            movement_gate: Default::default(),
            manual_input_revision: ManualInputRevision::default(),
            writer_sessions: test_writer_sessions(),
            admission_receipts: ReceiptAdmissionLedger::default(),
            world_generation: 1,
            movement_sequence: 0,
            last_worker_movement_sequence: None,
        };
        let (committed, mut result) = tokio::sync::oneshot::channel();
        actor
            .handle_fixture(SessionMessage::ForgetReconnectMemory { committed })
            .await;
        let ProxyToWorker::ForgetReconnectMemory(request) = worker_rx.try_recv().unwrap() else {
            panic!("expected a typed worker-only forget request");
        };
        actor
            .handle_worker(WorkerToProxy::ReconnectMemoryForgotten(
                wow_domain::RequestId(0),
                wow_control_proto::MemoryForgetOutcome::DurableCleared,
            ))
            .await;
        assert!(matches!(
            result.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert!(upstream_rx.try_recv().is_err());
        actor
            .handle_worker(WorkerToProxy::ReconnectMemoryForgotten(
                request,
                wow_control_proto::MemoryForgetOutcome::LocalOnlyFailed,
            ))
            .await;
        assert_eq!(
            result.await.unwrap(),
            wow_control_proto::MemoryForgetOutcome::LocalOnlyFailed
        );
    }

    #[tokio::test]
    async fn older_player_disconnect_preserves_newer_world_session() {
        let (_, rx) = mpsc::channel(8);
        let (worker_tx, _worker_rx) = mpsc::channel(32);
        let (upstream_tx, mut upstream_rx) = mpsc::channel(8);
        let (supervisor_tx, _supervisor_rx) = mpsc::channel(8);
        let mut actor = ConfiguredSessionActor {
            worker_lifecycle: test_worker_lifecycle(Some(WorkerGeneration::ZERO)),
            state: ConfiguredSessionState::new(
                AccountId(1),
                LaneId(1),
                Some(WorkerGeneration::ZERO),
            ),
            rx,
            worker_tx: Some(worker_tx),
            upstream_tx,
            supervisor_tx,
            diagnostics: test_diagnostics(),
            assistance_armed: tokio::sync::watch::channel(false).0,
            ownership_state: tokio::sync::watch::channel(
                crate::ownership::AccountOwnership::default().snapshot(),
            )
            .0,
            movement_gate: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            manual_input_revision: ManualInputRevision::default(),
            writer_sessions: test_writer_sessions(),
            admission_receipts: ReceiptAdmissionLedger::default(),
            world_generation: 1,
            movement_sequence: 0,
            last_worker_movement_sequence: None,
        };
        actor
            .handle_fixture(SessionMessage::PlayerAttached { connection: 1 })
            .await;
        assert!(
            upstream_rx.try_recv().is_err(),
            "unknown player scope must not queue a stop"
        );
        actor
            .handle_fixture(SessionMessage::PlayerAttached { connection: 2 })
            .await;
        assert!(
            upstream_rx.try_recv().is_err(),
            "unknown player scope must not queue a stop"
        );
        establish_fixture_upstream_writer(&mut actor, Some(2)).await;

        actor
            .handle_fixture(SessionMessage::Attended {
                connection: 1,
                event: Box::new(SessionMessage::WorldAuthoritative(false)),
            })
            .await;
        assert!(
            actor.state.world_authoritative,
            "older bridge must not clear newer authority"
        );

        actor
            .handle_fixture(SessionMessage::PlayerDetached { connection: 1 })
            .await;
        assert_eq!(actor.state.player.count(), 1);
        assert!(actor.state.upstream_connected);
        assert!(actor.state.world_authoritative);

        let (bot_on_tx, bot_on_rx) = tokio::sync::oneshot::channel();
        actor
            .handle_fixture(SessionMessage::BotOn {
                committed: Some(bot_on_tx),
            })
            .await;
        assert_eq!(bot_on_rx.await, Ok(true));
        assert!(actor.state.ownership.snapshot().bot_allowed());
        let (bot_off_tx, bot_off_rx) = tokio::sync::oneshot::channel();
        actor
            .handle_fixture(SessionMessage::BotOff {
                committed: Some(bot_off_tx),
            })
            .await;
        assert_eq!(
            bot_off_rx.await,
            Ok(BotOffOutcome {
                manual_committed: true,
                stop_queued: false
            })
        );
        assert!(
            upstream_rx.try_recv().is_err(),
            "unknown player scope must not queue a stop"
        );
        assert!(!actor.state.ownership.snapshot().bot_allowed());

        actor
            .handle_fixture(SessionMessage::PlayerDetached { connection: 2 })
            .await;
        assert_eq!(actor.state.player.count(), 0);
        assert!(!actor.state.upstream_connected);
        assert!(!actor.state.world_authoritative);

        // A delayed duplicate detach cannot tear down the next session.
        actor
            .handle_fixture(SessionMessage::UpstreamConnected(true))
            .await;
        actor
            .handle_fixture(SessionMessage::WorldAuthoritative(true))
            .await;
        actor
            .handle_fixture(SessionMessage::PlayerDetached { connection: 2 })
            .await;
        assert!(actor.state.world_authoritative);
        let (committed, enabled) = tokio::sync::oneshot::channel();
        actor
            .handle_fixture(SessionMessage::HeadlessReady {
                character_guid: 42,
                default_mission: wow_domain::MissionId(2),
                committed,
            })
            .await;
        assert_eq!(enabled.await, Ok(false));
        assert!(actor.state.player.operator_manual_off);
        assert!(!actor.state.ownership.snapshot().bot_allowed());

        let (committed, enabled) = tokio::sync::oneshot::channel();
        actor
            .handle_fixture(SessionMessage::BotOn {
                committed: Some(committed),
            })
            .await;
        assert_eq!(enabled.await, Ok(true));
        assert!(!actor.state.player.operator_manual_off);
        assert!(actor.state.ownership.snapshot().bot_allowed());
    }

    #[tokio::test]
    async fn player_login_starts_manual_off_without_an_unscoped_movement_stop() {
        let (_, rx) = mpsc::channel(8);
        let (worker_tx, mut worker_rx) = mpsc::channel(8);
        let (upstream_tx, mut upstream_rx) = mpsc::channel(8);
        let (supervisor_tx, mut supervisor_rx) = mpsc::channel(8);
        let mut state =
            ConfiguredSessionState::new(AccountId(1), LaneId(1), Some(WorkerGeneration::ZERO));
        state.upstream_connected = true;
        state.ownership = crate::ownership::AccountOwnership::new(ControlMode::Bot);
        let mut actor = ConfiguredSessionActor {
            worker_lifecycle: test_worker_lifecycle(state.worker),
            state,
            rx,
            worker_tx: Some(worker_tx),
            upstream_tx,
            supervisor_tx,
            diagnostics: test_diagnostics(),
            assistance_armed: tokio::sync::watch::channel(true).0,
            ownership_state: tokio::sync::watch::channel(
                crate::ownership::AccountOwnership::new(ControlMode::Bot).snapshot(),
            )
            .0,
            movement_gate: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            manual_input_revision: ManualInputRevision::default(),
            writer_sessions: test_writer_sessions(),
            admission_receipts: ReceiptAdmissionLedger::default(),
            world_generation: 1,
            movement_sequence: 0,
            last_worker_movement_sequence: None,
        };
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();

        actor
            .handle_fixture(SessionMessage::PreparePlayerLogin {
                connection: 10,
                ready: ready_tx,
            })
            .await;

        assert_eq!(ready_rx.await, Ok(true));
        assert!(matches!(
            supervisor_rx.recv().await,
            Some(SupervisorCommand::UpdatePause { set, .. }) if set.contains(PauseReasons::PLAYER_CONTROL)
        ));
        assert!(
            upstream_rx.try_recv().is_err(),
            "unknown player scope must not queue a stop"
        );
        assert_eq!(actor.state.ownership.snapshot().mode, ControlMode::Manual);
        assert!(!actor.state.ownership.snapshot().bot_allowed());
        assert!(matches!(
            worker_rx.recv().await,
            Some(ProxyToWorker::OwnershipChanged(owner)) if !owner.bot_allowed
        ));
    }

    async fn airborne_manual_actor_fixture(
        case: &str,
    ) -> (
        ConfiguredSessionActor,
        mpsc::Receiver<ProxyToWorker>,
        mpsc::Receiver<SupervisorCommand>,
        Instant,
        wow_domain::WorldPosition,
    ) {
        use wow_domain::{EntityId, WorldPosition};
        let (_, rx) = mpsc::channel(8);
        let (worker_tx, mut worker_rx) = mpsc::channel(16);
        let (upstream_tx, _upstream_rx) = mpsc::channel(8);
        let (supervisor_tx, supervisor_rx) = mpsc::channel(8);
        let mut state =
            ConfiguredSessionState::new(AccountId(1), LaneId(1), Some(WorkerGeneration::ZERO));
        let at = Instant::now();
        state.upstream_connected = true;
        state.player.bot_on();
        state.player.moved(at);
        state.ownership.player_attached_bot_on();
        state.ownership.player_movement_takeover();
        let owner = state.ownership.snapshot();
        let mut actor = ConfiguredSessionActor {
            worker_lifecycle: test_worker_lifecycle(state.worker),
            state,
            rx,
            worker_tx: Some(worker_tx),
            upstream_tx,
            supervisor_tx,
            diagnostics: test_diagnostics(),
            assistance_armed: tokio::sync::watch::channel(true).0,
            ownership_state: tokio::sync::watch::channel(owner).0,
            movement_gate: Default::default(),
            manual_input_revision: ManualInputRevision::default(),
            writer_sessions: test_writer_sessions(),
            admission_receipts: ReceiptAdmissionLedger::default(),
            world_generation: 7,
            movement_sequence: 0,
            last_worker_movement_sequence: None,
        };
        let position = WorldPosition {
            map: 1,
            point: Vec3::new(3., 4., 20.),
            orientation: 0.,
        };
        actor
            .handle_fixture(SessionMessage::Observation(
                ProtocolObservation::EnteredWorld {
                    character_guid: 1,
                    position: Some(position),
                },
            ))
            .await;
        assert!(matches!(
            worker_rx.try_recv(),
            Ok(ProxyToWorker::Observation(_))
        ));
        if case != "unwritten" {
            let prediction = LocalMovementPrediction {
                source: MovementProvenance::PlayerPrediction,
                owner: owner.generation,
                epoch: owner.movement_epoch,
                mover: EntityId(1),
                client_time: 41,
                observation: ProtocolObservation::PlayerPosition {
                    position,
                    moving: false,
                    flags: 0x1000,
                    client_time: 41,
                },
            };
            actor
                .handle_fixture(SessionMessage::MovementPrediction {
                    player_sequence: Some(1),
                    fall_land: false,
                    world: if case == "stale" { 6 } else { 7 },
                    prediction,
                })
                .await;
            if case == "accepted" {
                assert!(
                    matches!(worker_rx.try_recv(), Ok(ProxyToWorker::Observation(value)) if matches!(*value, ProtocolObservation::MovementPrediction(_)))
                );
            } else {
                assert!(worker_rx.try_recv().is_err());
            }
        }
        (actor, worker_rx, supervisor_rx, at, position)
    }

    #[tokio::test]
    async fn manual_airborne_accepted_prediction_holds_idle_reclaim_until_newer_landing() {
        let (mut actor, mut worker_rx, mut supervisor_rx, at, position) =
            airborne_manual_actor_fixture("accepted").await;
        let idle = at + actor.state.player.idle_window + std::time::Duration::from_secs(1);
        actor.handle_fixture(SessionMessage::Tick(idle)).await;
        assert!(
            !actor.state.ownership.snapshot().bot_allowed(),
            "accepted falling player motion must preserve manual owner beyond idle window"
        );
        assert!(supervisor_rx.try_recv().is_err());
        // A stale authoritative pose cannot clear the unresolved fall.
        actor
            .handle_fixture(SessionMessage::Observation(
                ProtocolObservation::PlayerPosition {
                    position,
                    moving: false,
                    flags: 0,
                    client_time: 40,
                },
            ))
            .await;
        assert!(worker_rx.try_recv().is_ok());
        actor
            .handle_fixture(SessionMessage::Tick(
                idle + std::time::Duration::from_secs(1),
            ))
            .await;
        assert!(!actor.state.ownership.snapshot().bot_allowed());
        // Only newer same-mover/world landing evidence permits idle reclaim.
        actor
            .handle_fixture(SessionMessage::Observation(
                ProtocolObservation::PlayerPosition {
                    position,
                    moving: false,
                    flags: 0,
                    client_time: 42,
                },
            ))
            .await;
        assert!(worker_rx.try_recv().is_ok());
        actor
            .handle_fixture(SessionMessage::Tick(
                idle + std::time::Duration::from_secs(2),
            ))
            .await;
        assert!(actor.state.ownership.snapshot().bot_allowed());
    }

    #[tokio::test]
    async fn manual_airborne_only_exact_fall_land_write_releases_manual_hold() {
        use wow_domain::EntityId;
        let (mut actor, mut worker_rx, _supervisor_rx, at, position) =
            airborne_manual_actor_fixture("accepted").await;
        let owner = actor.state.ownership.snapshot();
        let prediction = |mover, client_time, flags| LocalMovementPrediction {
            source: MovementProvenance::PlayerPrediction,
            owner: owner.generation,
            epoch: owner.movement_epoch,
            mover,
            client_time,
            observation: ProtocolObservation::PlayerPosition {
                position,
                moving: false,
                flags,
                client_time,
            },
        };
        for (world, mover, time, flags, fall_land) in [
            (7, EntityId(1), 42, 0, false),
            (6, EntityId(1), 43, 0, true),
            (7, EntityId(2), 43, 0, true),
            (7, EntityId(1), 40, 0, true),
            (7, EntityId(1), 44, 0x1000, true),
        ] {
            actor
                .handle_fixture(SessionMessage::MovementPrediction {
                    player_sequence: None,
                    world,
                    fall_land,
                    prediction: prediction(mover, time, flags),
                })
                .await;
            while worker_rx.try_recv().is_ok() {}
            assert!(actor.manual_airborne_blocks(at + std::time::Duration::from_secs(11)));
        }
        actor
            .handle_fixture(SessionMessage::MovementPrediction {
                player_sequence: None,
                world: 7,
                fall_land: true,
                prediction: prediction(EntityId(1), 45, 0),
            })
            .await;
        assert!(!actor.manual_airborne_blocks(Instant::now()));
        assert!(
            !actor.state.ownership.snapshot().bot_allowed(),
            "passive landing does not take ownership"
        );
        actor
            .handle_fixture(SessionMessage::Tick(
                Instant::now() + actor.state.player.idle_window + std::time::Duration::from_secs(1),
            ))
            .await;
        assert!(actor.state.ownership.snapshot().bot_allowed());
    }

    #[tokio::test]
    async fn exact_same_tick_written_fall_land_releases_only_current_ordered_manual_hold() {
        use wow_domain::EntityId;
        let (mut actor, mut worker_rx, _supervisor_rx, at, position) =
            airborne_manual_actor_fixture("accepted").await;
        let owner = actor.state.ownership.snapshot();
        let prediction = |mover, time, flags| LocalMovementPrediction {
            source: MovementProvenance::PlayerPrediction,
            owner: owner.generation,
            epoch: owner.movement_epoch,
            mover,
            client_time: time,
            observation: ProtocolObservation::PlayerPosition {
                position,
                moving: wow_state::position::has_movement_flags(flags),
                flags,
                client_time: time,
            },
        };
        // Exact captured same-tick falling flags, after a written predecessor.
        actor
            .handle_fixture(SessionMessage::MovementPrediction {
                world: 7,
                fall_land: false,
                player_sequence: Some(2),
                prediction: prediction(EntityId(1), 41, 0x1010),
            })
            .await;
        while worker_rx.try_recv().is_ok() {}
        // Equal ordinary write, old sequence, old client tick, wrong mover,
        // old world, no actual write evidence, stale authority.
        for (world, mover, time, flags, landing, sequence, stale_owner) in [
            (7, EntityId(1), 41, 0, false, Some(3), false),
            (7, EntityId(1), 41, 0, true, Some(2), false),
            (7, EntityId(1), 40, 0, true, Some(4), false),
            (7, EntityId(1), 41, 0, true, Some(3), false),
            (7, EntityId(2), 41, 0, true, Some(5), false),
            (6, EntityId(1), 41, 0, true, Some(6), false),
            (7, EntityId(1), 41, 0, true, None, false),
            (7, EntityId(1), 41, 0, true, Some(7), true),
        ] {
            let mut sample = prediction(mover, time, flags);
            if stale_owner {
                sample.owner =
                    wow_domain::OwnershipGeneration(owner.generation.get().wrapping_add(1));
            }
            actor
                .handle_fixture(SessionMessage::MovementPrediction {
                    world,
                    fall_land: landing,
                    player_sequence: sequence,
                    prediction: sample,
                })
                .await;
            while let Ok(message) = worker_rx.try_recv() {
                assert!(!matches!(message, ProxyToWorker::Observation(value)
                    if matches!(&*value, ProtocolObservation::MovementPrediction(pred)
                        if matches!(&pred.observation, ProtocolObservation::ManualFallLandWritten{..}))));
            }
            assert!(actor.manual_airborne_blocks(at + std::time::Duration::from_secs(3)));
        }
        let other_writer = actor.writer_sessions.allocate().unwrap();
        actor
            .handle(SessionMessage::Writer {
                writer: other_writer,
                event: Box::new(SessionMessage::MovementPrediction {
                    world: 7,
                    fall_land: true,
                    player_sequence: Some(8),
                    prediction: prediction(EntityId(1), 41, 0),
                }),
            })
            .await;
        assert!(actor.manual_airborne_blocks(at + std::time::Duration::from_secs(3)));
        // No write outcome (abandon/cancel) cannot create a typed receipt.
        actor
            .handle_fixture(SessionMessage::PlayerAirborneWriteAbandoned(
                ManualAirborneSample {
                    mover: EntityId(1),
                    map: position.map,
                    client_time: 41,
                    world: 7,
                },
            ))
            .await;
        assert!(actor.manual_airborne_blocks(at + std::time::Duration::from_secs(3)));
        actor
            .handle_fixture(SessionMessage::MovementPrediction {
                world: 7,
                fall_land: true,
                player_sequence: Some(9),
                prediction: prediction(EntityId(1), 41, 0),
            })
            .await;
        assert!(!actor.manual_airborne_blocks(Instant::now()));
        assert!(
            matches!(worker_rx.try_recv(), Ok(ProxyToWorker::Observation(value))
            if matches!(&*value, ProtocolObservation::MovementPrediction(pred)
                if matches!(&pred.observation, ProtocolObservation::ManualFallLandWritten{client_time:41,flags:0,..})))
        );
        assert!(!actor.state.ownership.snapshot().bot_allowed());
        // Replaying the same landing cannot manufacture another typed receipt.
        actor
            .handle_fixture(SessionMessage::MovementPrediction {
                world: 7,
                fall_land: true,
                player_sequence: Some(9),
                prediction: prediction(EntityId(1), 41, 0),
            })
            .await;
        assert!(
            matches!(worker_rx.try_recv(), Ok(ProxyToWorker::Observation(value))
            if matches!(&*value, ProtocolObservation::MovementPrediction(pred)
                if matches!(&pred.observation, ProtocolObservation::PlayerPosition{client_time:41,..})))
        );
        actor
            .handle_fixture(SessionMessage::Tick(
                Instant::now()
                    + actor.state.player.idle_window
                    + std::time::Duration::from_millis(50),
            ))
            .await;
        assert!(actor.state.ownership.snapshot().bot_allowed());
    }

    #[tokio::test]
    async fn same_tick_server_correction_invalidates_local_landing_order() {
        use wow_domain::EntityId;
        let (mut actor, mut worker_rx, _supervisor_rx, at, position) =
            airborne_manual_actor_fixture("accepted").await;
        let owner = actor.state.ownership.snapshot();
        actor
            .handle_fixture(SessionMessage::Observation(
                ProtocolObservation::PlayerPosition {
                    position,
                    moving: true,
                    flags: 0x1010,
                    client_time: 41,
                },
            ))
            .await;
        while worker_rx.try_recv().is_ok() {}
        actor
            .handle_fixture(SessionMessage::MovementPrediction {
                world: 7,
                fall_land: true,
                player_sequence: Some(2),
                prediction: LocalMovementPrediction {
                    source: MovementProvenance::PlayerPrediction,
                    owner: owner.generation,
                    epoch: owner.movement_epoch,
                    mover: EntityId(1),
                    client_time: 41,
                    observation: ProtocolObservation::PlayerPosition {
                        position,
                        moving: false,
                        flags: 0,
                        client_time: 41,
                    },
                },
            })
            .await;
        assert!(actor.manual_airborne_blocks(at + std::time::Duration::from_secs(3)));
        assert!(
            matches!(worker_rx.try_recv(), Ok(ProxyToWorker::Observation(value))
            if matches!(&*value, ProtocolObservation::MovementPrediction(pred)
                if matches!(pred.observation, ProtocolObservation::PlayerPosition{client_time:41,..})))
        );
        actor
            .handle_fixture(SessionMessage::Observation(
                ProtocolObservation::PlayerPosition {
                    position,
                    moving: false,
                    flags: 0,
                    client_time: 42,
                },
            ))
            .await;
        assert!(!actor.manual_airborne_blocks(Instant::now()));
    }

    #[tokio::test]
    async fn manual_airborne_hold_waits_for_evidence_not_elapsed_time() {
        let (mut actor, _worker_rx, _supervisor_rx, at, _position) =
            airborne_manual_actor_fixture("accepted").await;
        assert!(actor.manual_airborne_blocks(at + std::time::Duration::from_secs(11)));
        assert!(actor.manual_airborne_blocks(at + std::time::Duration::from_secs(21)));
        assert!(actor.state.manual_airborne.is_some());
    }

    #[tokio::test]
    async fn manual_airborne_provisional_abandonment_and_explicit_off_preserve_scope() {
        use wow_domain::EntityId;
        let (mut actor, mut worker_rx, _supervisor_rx, at, position) =
            airborne_manual_actor_fixture("unwritten").await;
        let sample = ManualAirborneSample {
            mover: EntityId(1),
            map: position.map,
            client_time: 41,
            world: 7,
        };
        let (committed, receiver) = tokio::sync::oneshot::channel();
        actor
            .handle_fixture(SessionMessage::PlayerMovement {
                at,
                airborne: Some(sample),
                committed,
            })
            .await;
        receiver.await.unwrap();
        assert!(actor.manual_airborne_blocks(at + std::time::Duration::from_secs(3)));
        actor
            .handle_fixture(SessionMessage::PlayerAirborneWriteAbandoned(
                ManualAirborneSample {
                    client_time: 42,
                    ..sample
                },
            ))
            .await;
        assert!(actor.manual_airborne_blocks(at + std::time::Duration::from_secs(3)));
        actor
            .handle_fixture(SessionMessage::PlayerAirborneWriteAbandoned(sample))
            .await;
        assert!(
            !actor.manual_airborne_blocks(at + std::time::Duration::from_secs(3)),
            "unwritten intent is not durable falling evidence"
        );
        while worker_rx.try_recv().is_ok() {}
        actor
            .handle_fixture(SessionMessage::Observation(
                ProtocolObservation::PlayerPosition {
                    position,
                    moving: false,
                    flags: 0x1000,
                    client_time: 43,
                },
            ))
            .await;
        assert!(
            actor.manual_airborne_blocks(at + std::time::Duration::from_secs(3)),
            "actual server falling also holds"
        );
        actor
            .handle_fixture(SessionMessage::BotOff { committed: None })
            .await;
        actor
            .handle_fixture(SessionMessage::Observation(
                ProtocolObservation::PlayerPosition {
                    position,
                    moving: false,
                    flags: 0,
                    client_time: 44,
                },
            ))
            .await;
        actor
            .handle_fixture(SessionMessage::Tick(
                at + std::time::Duration::from_secs(20),
            ))
            .await;
        assert!(!actor.state.ownership.snapshot().bot_allowed());
        assert!(actor.state.player.operator_manual_off);
    }

    #[tokio::test]
    async fn manual_airborne_stale_or_unwritten_prediction_does_not_create_hold() {
        for case in ["stale", "unwritten"] {
            let (mut actor, _worker_rx, mut supervisor_rx, at, _) =
                airborne_manual_actor_fixture(case).await;
            actor
                .handle_fixture(SessionMessage::Tick(
                    at + actor.state.player.idle_window + std::time::Duration::from_secs(1),
                ))
                .await;
            assert!(actor.state.ownership.snapshot().bot_allowed(), "{case}");
            assert!(supervisor_rx.try_recv().is_ok(), "{case}");
        }
    }

    #[tokio::test]
    async fn idle_resume_is_published_only_after_supervisor_accepts_resume() {
        let (_, rx) = mpsc::channel(8);
        let (worker_tx, mut worker_rx) = mpsc::channel(8);
        let (upstream_tx, _upstream_rx) = mpsc::channel(8);
        let (supervisor_tx, mut supervisor_rx) = mpsc::channel(8);
        let (assistance_armed, assistance_rx) = tokio::sync::watch::channel(false);
        let mut actor = ConfiguredSessionActor {
            worker_lifecycle: test_worker_lifecycle(Some(WorkerGeneration::ZERO)),
            state: ConfiguredSessionState::new(
                AccountId(1),
                LaneId(1),
                Some(WorkerGeneration::ZERO),
            ),
            rx,
            worker_tx: Some(worker_tx),
            upstream_tx,
            supervisor_tx,
            diagnostics: test_diagnostics(),
            assistance_armed,
            ownership_state: tokio::sync::watch::channel(
                crate::ownership::AccountOwnership::default().snapshot(),
            )
            .0,
            movement_gate: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            manual_input_revision: ManualInputRevision::default(),
            writer_sessions: test_writer_sessions(),
            admission_receipts: ReceiptAdmissionLedger::default(),
            world_generation: 1,
            movement_sequence: 0,
            last_worker_movement_sequence: None,
        };
        let moved_at = Instant::now();
        actor.state.upstream_connected = true;
        actor.state.player.bot_on();
        actor.state.player.moved(moved_at);
        actor.state.ownership.player_attached_bot_on();
        actor.state.ownership.player_movement_takeover();
        actor.publish_ownership().await;
        assert!(*assistance_rx.borrow());
        assert!(matches!(
            worker_rx.recv().await,
            Some(ProxyToWorker::OwnershipChanged(owner)) if !owner.bot_allowed
        ));

        let owner = actor.state.ownership.snapshot();
        let activity_at = moved_at + actor.state.player.idle_window / 2;
        actor
            .handle_fixture(SessionMessage::PlayerMovementContinued {
                at: activity_at,
                generation: OwnershipGeneration(owner.generation.get().saturating_add(1)),
            })
            .await;
        assert_eq!(
            actor.state.player.last_movement,
            Some(moved_at),
            "stale ownership cannot refresh control"
        );
        actor
            .handle_fixture(SessionMessage::PlayerMovementContinued {
                at: activity_at,
                generation: owner.generation,
            })
            .await;
        assert_eq!(
            actor.state.ownership.snapshot(),
            owner,
            "continuing movement does not transfer ownership"
        );
        actor
            .handle_fixture(SessionMessage::Tick(
                moved_at + actor.state.player.idle_window,
            ))
            .await;
        assert!(
            supervisor_rx.try_recv().is_err(),
            "the bot must not resume while manual movement is fresh"
        );
        assert!(!actor.state.ownership.snapshot().bot_allowed());
        let cast_at = activity_at + actor.state.player.idle_window / 2;
        let (committed, result) = tokio::sync::oneshot::channel();
        actor
            .handle_fixture(SessionMessage::PlayerCast {
                at: cast_at,
                committed,
            })
            .await;
        result.await.expect("player cast priority must commit");
        actor
            .handle_fixture(SessionMessage::Tick(
                activity_at + actor.state.player.idle_window,
            ))
            .await;
        assert!(
            supervisor_rx.try_recv().is_err(),
            "cast must restart the same idle delay"
        );
        actor
            .handle_fixture(SessionMessage::Tick(
                cast_at + actor.state.player.idle_window,
            ))
            .await;

        let command = supervisor_rx.recv().await.expect("resume request");
        assert!(matches!(
            command,
            SupervisorCommand::UpdatePause { lane: LaneId(1), set, clear }
                if set.is_empty() && clear.contains(PauseReasons::PLAYER_CONTROL)
        ));
        assert!(!actor.state.player.idle_resume_armed);
        assert!(actor.state.ownership.snapshot().bot_allowed());
        assert!(matches!(
            worker_rx.recv().await,
            Some(ProxyToWorker::OwnershipChanged(owner)) if owner.bot_allowed
        ));

        let ticket = actor.state.ownership.begin(ControlMode::Manual);
        assert!(actor.state.ownership.commit(ticket));
        actor.publish_ownership().await;
        assert!(!*assistance_rx.borrow());
    }

    #[tokio::test]
    async fn attended_cast_activity_extends_only_the_current_manual_lease() {
        let (mut actor, _worker_rx, _supervisor_rx, at, _) =
            airborne_manual_actor_fixture("unwritten").await;
        actor.state.player.attach(42);
        actor.state.world_authoritative = true;
        let writer = actor.writer_sessions.allocate().unwrap();
        assert!(actor.writer_sessions.register(writer, Some(42)));
        let owner = actor.state.ownership.snapshot().generation;
        let world = actor.world_generation;
        let end = at + Duration::from_secs(6);
        let event = |caster, world, owner, until| SessionMessage::Attended {
            connection: 42,
            event: Box::new(SessionMessage::Writer {
                writer,
                event: Box::new(SessionMessage::ChannelActivity {
                    caster: wow_domain::EntityId(caster),
                    world,
                    owner,
                    activity: CastActivity::CastUntil(until),
                }),
            }),
        };
        for (caster, scope, generation) in [
            (2, world, owner),
            (1, world + 1, owner),
            (1, world, OwnershipGeneration(owner.get() + 1)),
        ] {
            actor.handle(event(caster, scope, generation, end)).await;
            assert!(
                actor
                    .state
                    .player
                    .should_resume(end - Duration::from_millis(1))
            );
        }
        actor.handle(event(1, world, owner, end)).await;
        actor
            .handle_fixture(SessionMessage::Tick(end - Duration::from_millis(1)))
            .await;
        assert!(!actor.state.ownership.snapshot().bot_allowed());
        actor.handle_fixture(SessionMessage::Tick(end)).await;
        assert!(actor.state.ownership.snapshot().bot_allowed());
        actor
            .handle(event(1, world, owner, end + Duration::from_secs(2)))
            .await;
        assert_eq!(actor.state.player.resume_deadline(), None);
    }

    #[tokio::test]
    async fn closed_supervisor_keeps_manual_control_without_retrying_idle_handoff() {
        let (_, rx) = mpsc::channel(8);
        let (worker_tx, mut worker_rx) = mpsc::channel(8);
        let (upstream_tx, _upstream_rx) = mpsc::channel(8);
        let (supervisor_tx, supervisor_rx) = mpsc::channel(8);
        drop(supervisor_rx);
        let mut actor = ConfiguredSessionActor {
            worker_lifecycle: test_worker_lifecycle(Some(WorkerGeneration::ZERO)),
            state: ConfiguredSessionState::new(
                AccountId(1),
                LaneId(1),
                Some(WorkerGeneration::ZERO),
            ),
            rx,
            worker_tx: Some(worker_tx),
            upstream_tx,
            supervisor_tx,
            diagnostics: test_diagnostics(),
            assistance_armed: tokio::sync::watch::channel(false).0,
            ownership_state: tokio::sync::watch::channel(
                crate::ownership::AccountOwnership::default().snapshot(),
            )
            .0,
            movement_gate: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            manual_input_revision: ManualInputRevision::default(),
            writer_sessions: test_writer_sessions(),
            admission_receipts: ReceiptAdmissionLedger::default(),
            world_generation: 1,
            movement_sequence: 0,
            last_worker_movement_sequence: None,
        };
        let moved_at = Instant::now();
        actor.state.upstream_connected = true;
        actor.state.player.bot_on();
        actor.state.player.moved(moved_at);
        actor.state.ownership.player_attached_bot_on();
        actor.state.ownership.player_movement_takeover();

        let idle_deadline = moved_at + actor.state.player.idle_window;
        actor
            .handle_fixture(SessionMessage::Tick(idle_deadline))
            .await;

        assert!(actor.state.player.idle_resume_armed);
        assert!(!actor.state.ownership.snapshot().bot_allowed());
        assert!(worker_rx.try_recv().is_err());
        actor
            .handle_fixture(SessionMessage::Tick(
                idle_deadline + Duration::from_millis(250),
            ))
            .await;
        assert!(worker_rx.try_recv().is_err());
    }

    async fn queued_manual_handoff_stop_fixture() -> (ConfiguredSessionActor, GameplayDispatch) {
        let (_, rx) = mpsc::channel(8);
        let (upstream_tx, mut upstream_rx) = mpsc::channel(8);
        let (supervisor_tx, _supervisor_rx) = mpsc::channel(8);
        let mut state = ConfiguredSessionState::new(AccountId(1), LaneId(1), None);
        state.upstream_connected = true;
        state.world_authoritative = true;
        state.player.enter_attended_manual();
        state.ownership.player_attached_manual_off();
        let owner = state.ownership.snapshot();
        let mut actor = ConfiguredSessionActor {
            worker_lifecycle: test_worker_lifecycle(state.worker),
            state,
            rx,
            worker_tx: None,
            upstream_tx,
            supervisor_tx,
            diagnostics: test_diagnostics(),
            assistance_armed: tokio::sync::watch::channel(false).0,
            ownership_state: tokio::sync::watch::channel(owner).0,
            movement_gate: Default::default(),
            manual_input_revision: ManualInputRevision::default(),
            writer_sessions: test_writer_sessions(),
            admission_receipts: ReceiptAdmissionLedger::default(),
            world_generation: 7,
            movement_sequence: 0,
            last_worker_movement_sequence: None,
        };
        actor
            .handle_fixture(SessionMessage::Observation(
                ProtocolObservation::EnteredWorld {
                    character_guid: 1,
                    position: Some(wow_domain::WorldPosition {
                        map: 1,
                        point: Vec3::new(3., 4., 20.),
                        orientation: 0.,
                    }),
                },
            ))
            .await;
        assert!(actor.send_movement_stop());
        let queued = upstream_rx.try_recv().expect("actual queued handoff stop");
        assert!(matches!(queued.command(), GameplayCommand::StopMovement));
        assert!(queued.is_current(*actor.ownership_state.borrow(), actor.world_generation));
        let position = wow_domain::WorldPosition {
            map: 1,
            point: Vec3::new(3., 4., 20.),
            orientation: 0.,
        };
        assert!(queued.owned_stop_matches(Some(wow_domain::EntityId(1)), None, Some(position), 0));
        assert!(!queued.owned_stop_matches(Some(wow_domain::EntityId(2)), None, Some(position), 0));
        assert!(!queued.owned_stop_matches(
            Some(wow_domain::EntityId(1)),
            Some(wow_domain::EntityId(2)),
            Some(position),
            0
        ));
        assert!(!queued.owned_stop_matches(
            Some(wow_domain::EntityId(1)),
            None,
            Some(wow_domain::WorldPosition { map: 2, ..position }),
            0
        ));
        assert!(!queued.owned_stop_matches(
            Some(wow_domain::EntityId(1)),
            None,
            Some(position),
            0x0200
        ));
        assert!(!queued.owned_stop_matches(
            Some(wow_domain::EntityId(1)),
            None,
            Some(position),
            0x1000
        ));
        assert!(queued.requires_write_fence());
        (actor, queued)
    }

    #[tokio::test]
    async fn queued_manual_handoff_stop_is_stale_after_same_owner_explicit_input() {
        let (mut actor, queued) = queued_manual_handoff_stop_fixture().await;
        let original = *actor.ownership_state.borrow();
        let (committed, ack) = tokio::sync::oneshot::channel();
        actor
            .handle_fixture(SessionMessage::PlayerCast {
                at: Instant::now(),
                committed,
            })
            .await;
        assert_eq!(ack.await, Ok(()));
        let current = *actor.ownership_state.borrow();
        assert!(current.permits(ClientKind::Player));
        assert_eq!(current.generation, original.generation);
        assert_eq!(current.movement_epoch, original.movement_epoch);
        assert!(
            !queued.is_current(current, actor.world_generation),
            "an older queued stop cannot interrupt newer explicit player input"
        );
    }

    fn written_manual_continuation_fixture(
        owner: crate::ownership::OwnershipSnapshot,
        source: MovementProvenance,
        displaced: bool,
    ) -> LocalMovementPrediction {
        let position = wow_domain::WorldPosition {
            map: 1,
            point: Vec3::new(if displaced { 4. } else { 3. }, 4., 20.),
            orientation: 0.,
        };
        LocalMovementPrediction {
            source,
            owner: owner.generation,
            epoch: owner.movement_epoch,
            mover: wow_domain::EntityId(1),
            client_time: 44,
            observation: ProtocolObservation::PlayerPosition {
                position,
                moving: displaced,
                flags: u32::from(displaced),
                client_time: 44,
            },
        }
    }

    #[tokio::test]
    async fn queued_manual_handoff_stop_is_stale_after_written_displaced_continuation() {
        let (mut actor, queued) = queued_manual_handoff_stop_fixture().await;
        let owner = *actor.ownership_state.borrow();
        let prediction =
            written_manual_continuation_fixture(owner, MovementProvenance::PlayerPrediction, true);
        let before = wow_domain::WorldPosition {
            map: 1,
            point: Vec3::new(3., 4., 20.),
            orientation: 0.,
        };
        // Same shared helper as the successful fenced relay write, before
        // the actor consumes its subsequent local movement observation.
        assert!(actor.manual_input_revision.record_written_continuation(
            true,
            true,
            Some(before),
            prediction.position()
        ));
        let current = actor
            .manual_input_revision
            .stamp(*actor.ownership_state.borrow());
        assert!(!queued.is_current(current, actor.world_generation));
        actor
            .handle_fixture(SessionMessage::MovementPrediction {
                world: actor.world_generation,
                prediction,
                fall_land: false,
                player_sequence: None,
            })
            .await;
        assert_eq!(
            actor
                .manual_input_revision
                .stamp(*actor.ownership_state.borrow()),
            current
        );
        assert_eq!(current.generation, owner.generation);
        assert_eq!(current.movement_epoch, owner.movement_epoch);
        assert!(current.permits(ClientKind::Player));
        assert!(!actor.state.player.idle_resume_armed);
        assert!(!queued.is_current(current, actor.world_generation));
    }

    #[tokio::test]
    async fn stationary_or_stale_manual_feedback_does_not_invalidate_queued_handoff_stop() {
        let (mut actor, queued) = queued_manual_handoff_stop_fixture().await;
        let owner = *actor.ownership_state.borrow();
        let before = wow_domain::WorldPosition {
            map: 1,
            point: Vec3::new(3., 4., 20.),
            orientation: 0.,
        };
        let displaced =
            written_manual_continuation_fixture(owner, MovementProvenance::PlayerPrediction, true)
                .position();
        for (written, eligible, accepted) in [
            (false, true, displaced),
            (true, false, displaced),
            (true, true, Some(before)),
            (true, true, None),
            (
                true,
                true,
                Some(wow_domain::WorldPosition { map: 2, ..before }),
            ),
        ] {
            assert!(!actor.manual_input_revision.record_written_continuation(
                written,
                eligible,
                Some(before),
                accepted
            ));
            assert!(
                queued.is_current(
                    actor
                        .manual_input_revision
                        .stamp(*actor.ownership_state.borrow()),
                    actor.world_generation
                )
            );
        }
        for (world, source, displaced) in [
            (7, MovementProvenance::PlayerPrediction, false),
            (6, MovementProvenance::PlayerPrediction, true),
            (7, MovementProvenance::BotPrediction, true),
        ] {
            actor
                .handle_fixture(SessionMessage::MovementPrediction {
                    world,
                    prediction: written_manual_continuation_fixture(owner, source, displaced),
                    fall_land: false,
                    player_sequence: None,
                })
                .await;
            assert!(queued.is_current(*actor.ownership_state.borrow(), actor.world_generation));
        }
        assert!(!actor.state.player.idle_resume_armed);
    }

    #[tokio::test]
    async fn queued_manual_handoff_stop_is_stale_after_world_change() {
        let (actor, queued) = queued_manual_handoff_stop_fixture().await;
        assert!(
            !queued.is_current(*actor.ownership_state.borrow(), actor.world_generation + 1),
            "an old-world queued stop cannot be rebound to the current mover"
        );
    }

    fn retired_worker_dispatch_fixture() -> (
        ConfiguredSessionActor,
        mpsc::Receiver<GameplayDispatch>,
        tokio::sync::watch::Sender<WorkerLifecycle>,
    ) {
        let (_, rx) = mpsc::channel(8);
        let (upstream_tx, upstream_rx) = mpsc::channel(8);
        let (supervisor_tx, _supervisor_rx) = mpsc::channel(8);
        let worker = WorkerGeneration(1);
        let mut state = ConfiguredSessionState::new(AccountId(1), LaneId(1), Some(worker));
        state.ownership = crate::ownership::AccountOwnership::new(ControlMode::Bot);
        let owner = state.ownership.snapshot();
        let (lifecycle, worker_lifecycle) =
            tokio::sync::watch::channel(WorkerLifecycle::Ready(worker));
        (
            ConfiguredSessionActor {
                state,
                rx,
                worker_tx: None,
                upstream_tx,
                supervisor_tx,
                diagnostics: test_diagnostics(),
                assistance_armed: tokio::sync::watch::channel(false).0,
                ownership_state: tokio::sync::watch::channel(owner).0,
                movement_gate: Default::default(),
                manual_input_revision: ManualInputRevision::default(),
                writer_sessions: test_writer_sessions(),
                admission_receipts: ReceiptAdmissionLedger::default(),
                worker_lifecycle,
                world_generation: 7,
                movement_sequence: 0,
                last_worker_movement_sequence: None,
            },
            upstream_rx,
            lifecycle,
        )
    }

    fn receipt_fixture_action(id: u64, scope: AdmissionScope) -> WorkerToProxy {
        use wow_domain::{PlanOrigin, SendableAction, TaskId, ValidatedAction, ValidityStamp};
        WorkerToProxy::Action(SendableAction::from_validated(ValidatedAction {
            id: ActionId(id),
            task: TaskId(1),
            origin: PlanOrigin::SystemPolicy,
            stamp: ValidityStamp {
                worker: scope.worker,
                ownership: scope.owner,
                movement: scope.epoch,
                ..Default::default()
            },
            command: GameplayCommand::StopMovement,
        }))
    }

    fn loot_queue_bind_actor_action(
        id: u64,
        scope: AdmissionScope,
        command: GameplayCommand,
    ) -> WorkerToProxy {
        use wow_domain::{PlanOrigin, SendableAction, TaskId, ValidatedAction, ValidityStamp};
        WorkerToProxy::Action(SendableAction::from_validated(ValidatedAction {
            id: ActionId(id),
            task: TaskId(1),
            origin: PlanOrigin::SystemPolicy,
            stamp: ValidityStamp {
                worker: scope.worker,
                ownership: scope.owner,
                movement: scope.epoch,
                ..Default::default()
            },
            command,
        }))
    }

    #[tokio::test]
    async fn trainer_admission_actor_binds_actual_queue_and_definite_nonqueue_only() {
        use wow_control_proto::{TrainerAdmissionEvent, TrainerAdmissionPhase as Phase};
        use wow_domain::EntityId;
        for closed in [false, true] {
            let (mut actor, mut queued, _) = retired_worker_dispatch_fixture();
            let (tx, mut results) = mpsc::channel(8);
            actor.worker_tx = Some(tx);
            let scope = actor.admission_scope().unwrap();
            if closed {
                queued.close();
            }
            actor
                .handle(SessionMessage::Worker(loot_queue_bind_actor_action(
                    91,
                    scope,
                    GameplayCommand::TrainerBuy {
                        trainer: EntityId(42),
                        spell: 116,
                    },
                )))
                .await;
            let ProxyToWorker::TrainerAdmission(event) = results.try_recv().unwrap() else {
                panic!("exact trainer admission");
            };
            assert_eq!(event.key.trainer, EntityId(42));
            assert_eq!(event.key.spell, 116);
            assert_eq!(event.key.action, ActionId(91));
            assert_eq!(event.key.worker, scope.worker);
            assert_eq!(event.key.owner, scope.owner);
            assert_eq!(event.key.epoch, scope.epoch);
            assert_eq!(
                event.phase,
                if closed {
                    Phase::RejectedBeforeQueue
                } else {
                    Phase::Queued
                }
            );
            assert!(matches!(
                results.try_recv(),
                Ok(ProxyToWorker::ActionResult {
                    action: ActionId(91),
                    ..
                })
            ));
            if closed {
                assert!(queued.try_recv().is_err());
            } else {
                let identity = queued.try_recv().unwrap().admission_identity().unwrap();
                assert_eq!(event.key, identity.trainer_key(EntityId(42), 116));
                let terminal = TrainerAdmissionEvent {
                    key: event.key,
                    phase: Phase::Written,
                };
                let mut stale = terminal;
                stale.key.world += 1;
                actor
                    .handle(SessionMessage::Writer {
                        writer: scope.writer,
                        event: Box::new(SessionMessage::TrainerAdmission(stale)),
                    })
                    .await;
                assert!(
                    results.try_recv().is_err(),
                    "stale world writer evidence cannot reach worker"
                );
                actor
                    .handle(SessionMessage::Writer {
                        writer: scope.writer,
                        event: Box::new(SessionMessage::TrainerAdmission(terminal)),
                    })
                    .await;
                assert!(
                    matches!(results.try_recv(),Ok(ProxyToWorker::TrainerAdmission(value)) if value==terminal)
                );
            }
        }
    }

    #[tokio::test]
    async fn loot_queue_bind_actor_actual_admission_carries_exact_identity() {
        let (mut actor, mut queued, _) = retired_worker_dispatch_fixture();
        let (tx, mut results) = mpsc::channel(8);
        actor.worker_tx = Some(tx);
        let scope = actor.admission_scope().unwrap();
        actor
            .handle(SessionMessage::Worker(loot_queue_bind_actor_action(
                91,
                scope,
                GameplayCommand::Loot(wow_domain::EntityId(42)),
            )))
            .await;
        let dispatch = queued.try_recv().unwrap();
        let key = dispatch.admission_identity().unwrap();
        let result = results.try_recv().unwrap();
        assert!(matches!(result,ProxyToWorker::ActionResult {
            action:ActionId(91),result:ActionTransportResult::Accepted,loot_admission:Some(binding)
        } if binding.key.account==scope.account && binding.key.lane==scope.lane
            && binding.key.worker==scope.worker && binding.key.writer==scope.writer.0
            && binding.key.world==scope.world && binding.key.owner==scope.owner
            && binding.key.epoch==scope.epoch && binding.key.action==key.action
            && binding.key.sequence==key.sequence && binding.key.target==wow_domain::EntityId(42)
            && binding.key.kind==wow_control_proto::PhysicalLootKind::Direct
            && binding.submitted_stamp.worker==scope.worker));
        assert!(results.try_recv().is_err());
    }

    #[tokio::test]
    async fn loot_queue_bind_actor_no_binding_for_full_closed_or_nonloot() {
        let (mut actor, mut queued, _) = retired_worker_dispatch_fixture();
        let (tx, mut results) = mpsc::channel(8);
        actor.worker_tx = Some(tx);
        let scope = actor.admission_scope().unwrap();
        actor
            .handle(SessionMessage::Worker(loot_queue_bind_actor_action(
                90,
                scope,
                GameplayCommand::QueryQuestGivers,
            )))
            .await;
        assert!(matches!(
            results.try_recv(),
            Ok(ProxyToWorker::ActionResult {
                result: ActionTransportResult::Accepted,
                loot_admission: None,
                ..
            })
        ));
        queued.try_recv().unwrap();
        for movement in 1..=8 {
            actor
                .handle(SessionMessage::Worker(WorkerToProxy::Movement {
                    movement: MovementId(movement),
                    epoch: scope.epoch,
                    destination: Vec3::new(1., 2., 3.),
                }))
                .await;
        }
        actor
            .handle(SessionMessage::Worker(loot_queue_bind_actor_action(
                91,
                scope,
                GameplayCommand::Loot(wow_domain::EntityId(42)),
            )))
            .await;
        assert!(matches!(
            results.try_recv(),
            Ok(ProxyToWorker::ActionResult {
                result: ActionTransportResult::Rejected { .. },
                loot_admission: None,
                ..
            })
        ));
        drop(queued);
        actor
            .handle(SessionMessage::Worker(loot_queue_bind_actor_action(
                92,
                scope,
                GameplayCommand::UseGameObject(wow_domain::EntityId(42)),
            )))
            .await;
        assert!(matches!(
            results.try_recv(),
            Ok(ProxyToWorker::ActionResult {
                result: ActionTransportResult::Rejected { .. },
                loot_admission: None,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn actor_admission_ledger_records_exact_queued_identity_without_write() {
        use super::super::admission_receipts::AdmissionState;
        let (mut actor, mut queued, _lifecycle) = retired_worker_dispatch_fixture();
        let scope = actor.admission_scope().unwrap();
        actor
            .handle(SessionMessage::Worker(receipt_fixture_action(50, scope)))
            .await;
        let dispatch = queued.try_recv().expect("actual admitted action");
        let (_, _, sequence, _) = dispatch.bot_stamp().unwrap();
        let identity = AdmissionIdentity {
            scope,
            action: ActionId(50),
            sequence,
        };
        assert_eq!(dispatch.admission_identity(), Some(identity));
        assert!(
            matches!(dispatch, GameplayDispatch::BotAction { writer, action_id: Some(ActionId(50)), .. } if writer == scope.writer)
        );
        assert_eq!(
            actor
                .admission_receipts
                .get(identity)
                .map(|record| record.state),
            Some(AdmissionState::Queued)
        );
    }

    #[tokio::test]
    async fn actor_admission_ledger_records_exact_queue_full_and_closed_rejection() {
        use super::super::admission_receipts::AdmissionState;
        let (mut actor, queued, _lifecycle) = retired_worker_dispatch_fixture();
        let scope = actor.admission_scope().unwrap();
        for movement in 1..=8 {
            actor
                .handle(SessionMessage::Worker(WorkerToProxy::Movement {
                    movement: MovementId(movement),
                    epoch: scope.epoch,
                    destination: Vec3::new(1., 2., 3.),
                }))
                .await;
        }
        assert_eq!(queued.len(), 8);
        actor
            .handle(SessionMessage::Worker(receipt_fixture_action(51, scope)))
            .await;
        let identity = AdmissionIdentity {
            scope,
            action: ActionId(51),
            sequence: actor.movement_sequence,
        };
        assert_eq!(queued.len(), 8);
        assert_eq!(
            actor
                .admission_receipts
                .get(identity)
                .map(|record| record.state),
            Some(AdmissionState::RejectedBeforeQueue(
                "upstream dispatch queue full".into()
            ))
        );
        drop(queued);
        actor
            .handle(SessionMessage::Worker(receipt_fixture_action(52, scope)))
            .await;
        let identity = AdmissionIdentity {
            scope,
            action: ActionId(52),
            sequence: actor.movement_sequence,
        };
        assert_eq!(
            actor
                .admission_receipts
                .get(identity)
                .map(|record| record.state),
            Some(AdmissionState::RejectedBeforeQueue(
                "upstream closed".into()
            ))
        );
    }

    #[tokio::test]
    async fn late_queue_result_cannot_recreate_evicted_actual_admission_identity() {
        use super::super::admission_receipts::AdmissionState;
        let (mut actor, mut queued, _lifecycle) = retired_worker_dispatch_fixture();
        actor.admission_receipts = ReceiptAdmissionLedger::new(1, 1);
        let shared = actor.admission_receipts.clone();
        let scope = actor.admission_scope().unwrap();
        let mut identities = Vec::new();
        // Real actor prepare/try_enqueue/result path with intentionally
        // small diagnostic retention, never a gameplay admission cap.
        for action in 61..=63 {
            actor
                .handle(SessionMessage::Worker(receipt_fixture_action(
                    action, scope,
                )))
                .await;
            identities.push(
                queued
                    .try_recv()
                    .expect("actual admitted action")
                    .admission_identity()
                    .unwrap(),
            );
        }
        let old = identities[0];
        let current = identities[2];
        assert!(
            shared.get(old).is_none(),
            "old terminal history was already evicted"
        );
        assert_eq!(
            shared.get(current).map(|record| record.state),
            Some(AdmissionState::Queued)
        );
        let now = Instant::now();
        assert!(
            shared
                .record_queue(old, &ActionTransportResult::Accepted, now)
                .is_empty()
        );
        assert!(
            shared
                .record_queue(
                    old,
                    &ActionTransportResult::Rejected {
                        reason: "late contradictory reply".into()
                    },
                    now
                )
                .is_empty()
        );
        assert!(
            shared.get(old).is_none(),
            "a late result cannot re-adopt an evicted exact key"
        );
        assert_eq!(
            shared.get(current).map(|record| record.state),
            Some(AdmissionState::Queued)
        );
    }

    #[test]
    fn queue_result_without_exact_preparation_does_not_create_admission() {
        let (actor, _queued, _lifecycle) = retired_worker_dispatch_fixture();
        let scope = actor.admission_scope().unwrap();
        let identity = AdmissionIdentity {
            scope,
            action: ActionId(64),
            sequence: 1,
        };
        let ledger = actor.admission_receipts.clone();
        let now = Instant::now();
        assert!(
            ledger
                .record_queue(
                    identity,
                    &ActionTransportResult::Rejected {
                        reason: "unbound reply".into()
                    },
                    now
                )
                .is_empty()
        );
        assert!(ledger.get(identity).is_none());
        assert!(
            ledger
                .record_queue(identity, &ActionTransportResult::Accepted, now)
                .is_empty()
        );
        assert!(ledger.get(identity).is_none());
    }

    #[test]
    fn exact_admission_preparation_is_visible_to_shared_writer_before_queue_result() {
        use super::super::admission_receipts::AdmissionState;
        let (actor, _queued, _lifecycle) = retired_worker_dispatch_fixture();
        let scope = actor.admission_scope().unwrap();
        let identity = AdmissionIdentity {
            scope,
            action: ActionId(71),
            sequence: 1,
        };
        let now = Instant::now();
        let ledger = actor.admission_receipts.clone();
        let writer_ledger = ledger.clone();
        // Same actor prepare-before-try_send boundary as the actual command.
        ledger.prepare(identity, now);
        let (tx, mut rx) = mpsc::channel(1);
        tx.try_send(GameplayDispatch::BotAction {
            writer: scope.writer,
            admission: Some(Box::new(identity)),
            command: GameplayCommand::StopMovement,
            action_id: Some(identity.action),
            owned_stop_scope: None,
            generation: scope.owner,
            movement_epoch: scope.epoch,
            sequence: identity.sequence,
            world_generation: scope.world,
        })
        .unwrap();
        let received = rx.try_recv().unwrap();
        assert_eq!(received.admission_identity(), Some(identity));
        assert_eq!(
            writer_ledger.get(identity).map(|record| record.state),
            Some(AdmissionState::Prepared)
        );
        ledger.record_queue(identity, &ActionTransportResult::Accepted, now);
        assert_eq!(
            writer_ledger.get(identity).map(|record| record.state),
            Some(AdmissionState::Queued)
        );
        ledger.prepare(identity, now);
        assert_eq!(
            writer_ledger.get(identity).map(|record| record.state),
            Some(AdmissionState::Queued)
        );
    }

    #[test]
    fn admission_ledger_pending_bounds_scope_retirement_and_immutable_terminal_history() {
        use super::super::admission_receipts::{AdmissionState, AdmissionUnknown};
        let (actor, _queued, _lifecycle) = retired_worker_dispatch_fixture();
        let scope = actor.admission_scope().unwrap();
        let now = Instant::now();
        let ledger = ReceiptAdmissionLedger::new(2, 2);
        let key = |sequence| AdmissionIdentity {
            scope,
            action: ActionId(sequence),
            sequence,
        };
        for sequence in 1..=3 {
            ledger.prepare(key(sequence), now);
            ledger.record_queue(key(sequence), &ActionTransportResult::Accepted, now);
        }
        assert_eq!(
            ledger.get(key(1)).map(|record| record.state),
            Some(AdmissionState::Unknown(AdmissionUnknown::PendingCapacity))
        );
        assert_eq!(
            ledger.get(key(2)).map(|record| record.state),
            Some(AdmissionState::Queued)
        );
        ledger.record_queue(key(1), &ActionTransportResult::Accepted, now);
        assert_eq!(
            ledger.get(key(1)).map(|record| record.state),
            Some(AdmissionState::Unknown(AdmissionUnknown::PendingCapacity))
        );
        ledger.reap(Some(scope), now + Duration::from_secs(10));
        assert_eq!(
            ledger.get(key(2)).map(|r| r.state),
            Some(AdmissionState::Queued)
        );
        ledger.reap(None, now + Duration::from_secs(10));
        assert!(
            ledger.get(key(1)).is_none(),
            "only already-terminal history may be evicted"
        );
        for sequence in 2..=3 {
            assert_eq!(
                ledger.get(key(sequence)).map(|record| record.state),
                Some(AdmissionState::Unknown(AdmissionUnknown::ScopeRetired))
            );
        }
        ledger.record_queue(
            key(3),
            &ActionTransportResult::Rejected {
                reason: "late contradictory result".into(),
            },
            now,
        );
        assert_eq!(
            ledger.get(key(3)).map(|record| record.state),
            Some(AdmissionState::Unknown(AdmissionUnknown::ScopeRetired))
        );
    }

    #[test]
    fn admission_ledger_current_scope_retirement_is_unknown_not_rejection() {
        use super::super::admission_receipts::{AdmissionState, AdmissionUnknown};
        let (actor, _queued, _lifecycle) = retired_worker_dispatch_fixture();
        let scope = actor.admission_scope().unwrap();
        let now = Instant::now();
        let identity = AdmissionIdentity {
            scope,
            action: ActionId(50),
            sequence: 1,
        };
        let ledger = ReceiptAdmissionLedger::default();
        ledger.prepare(identity, now);
        ledger.record_queue(identity, &ActionTransportResult::Accepted, now);
        ledger.reap(Some(scope), now);
        assert_eq!(
            ledger.get(identity).map(|record| record.state),
            Some(AdmissionState::Queued)
        );
        ledger.reap(
            Some(AdmissionScope {
                writer: WriterSessionId(scope.writer.0 + 1),
                ..scope
            }),
            now,
        );
        assert_eq!(
            ledger.get(identity).map(|record| record.state),
            Some(AdmissionState::Unknown(AdmissionUnknown::ScopeRetired))
        );
    }

    #[tokio::test]
    async fn queued_bot_actions_cannot_survive_retired_worker_before_actor_notice() {
        use wow_domain::{
            ActionId, PlanOrigin, SendableAction, TaskId, ValidatedAction, ValidityStamp,
        };
        let (mut actor, mut queued, lifecycle) = retired_worker_dispatch_fixture();
        let owner = *actor.ownership_state.borrow();
        let action = SendableAction::from_validated(ValidatedAction {
            id: ActionId(8),
            task: TaskId(1),
            origin: PlanOrigin::SystemPolicy,
            stamp: ValidityStamp {
                worker: WorkerGeneration(1),
                ownership: owner.generation,
                movement: owner.movement_epoch,
                ..Default::default()
            },
            command: GameplayCommand::StopMovement,
        });
        actor
            .handle_fixture(SessionMessage::Worker(WorkerToProxy::Action(action)))
            .await;
        actor
            .handle_fixture(SessionMessage::Worker(WorkerToProxy::Movement {
                movement: MovementId(1),
                epoch: owner.movement_epoch,
                destination: Vec3::new(1., 2., 3.),
            }))
            .await;
        actor
            .handle_fixture(SessionMessage::Worker(WorkerToProxy::StopMovement {
                movement: MovementId(2),
                epoch: owner.movement_epoch,
            }))
            .await;
        let queued = [
            queued.try_recv().unwrap(),
            queued.try_recv().unwrap(),
            queued.try_recv().unwrap(),
        ];
        let expected = Some(WorkerGeneration(1));
        assert!(queued.iter().all(|dispatch| dispatch.is_current_for_worker(
            owner,
            actor.world_generation,
            *lifecycle.borrow(),
            expected
        )));
        for status in [
            WorkerLifecycle::Starting(WorkerGeneration(1)),
            WorkerLifecycle::Ready(WorkerGeneration(2)),
        ] {
            assert!(
                queued
                    .iter()
                    .all(|dispatch| !dispatch.is_current_for_worker(
                        owner,
                        actor.world_generation,
                        status,
                        expected
                    ))
            );
        }
        lifecycle.send_replace(WorkerLifecycle::Retired(WorkerGeneration(1)));
        // No WorkerUnavailable message has reached the actor. The old owner
        // and world remain exact, so only current worker lifecycle can fence.
        assert_eq!(*actor.ownership_state.borrow(), owner);
        assert!(actor.state.worker_running);
        assert!(
            queued
                .iter()
                .all(|dispatch| !dispatch.is_current_for_worker(
                    owner,
                    actor.world_generation,
                    *lifecycle.borrow(),
                    expected
                )),
            "retired worker dispatch must not reach either relay write gate"
        );
        let manual = crate::ownership::AccountOwnership::new(ControlMode::Manual).snapshot();
        let handoff = GameplayDispatch::proxy_handoff_stop(
            manual,
            actor.world_generation,
            wow_domain::EntityId(1),
            1,
        )
        .expect("exact manual scope");
        assert!(
            handoff.is_current_for_worker(
                manual,
                actor.world_generation,
                *lifecycle.borrow(),
                expected
            ),
            "retired worker must not block exact proxy-local manual cleanup"
        );
    }

    #[tokio::test]
    async fn retired_worker_rejects_new_legacy_movement_and_stop_before_actor_notice() {
        let (mut actor, mut queued, lifecycle) = retired_worker_dispatch_fixture();
        let owner = *actor.ownership_state.borrow();
        lifecycle.send_replace(WorkerLifecycle::Retired(WorkerGeneration(1)));
        actor
            .handle_fixture(SessionMessage::Worker(WorkerToProxy::Movement {
                movement: MovementId(1),
                epoch: owner.movement_epoch,
                destination: Vec3::new(1., 2., 3.),
            }))
            .await;
        actor
            .handle_fixture(SessionMessage::Worker(WorkerToProxy::StopMovement {
                movement: MovementId(2),
                epoch: owner.movement_epoch,
            }))
            .await;
        assert_eq!(*actor.ownership_state.borrow(), owner);
        assert!(actor.state.worker_running);
        assert!(
            queued.try_recv().is_err(),
            "retired legacy worker commands cannot be admitted"
        );
    }

    async fn establish_fixture_upstream_writer(
        actor: &mut ConfiguredSessionActor,
        attended: Option<u64>,
    ) -> (WriterSessionId, u64) {
        let writer = actor.writer_sessions.allocate().unwrap();
        let (committed, ack) = tokio::sync::oneshot::channel();
        let registration = SessionMessage::RegisterWriter { writer, committed };
        let registration = if let Some(connection) = attended {
            SessionMessage::Attended {
                connection,
                event: Box::new(registration),
            }
        } else {
            registration
        };
        actor.handle(registration).await;
        let (_, world) = ack.await.expect("actual initial writer fence");
        let ready = SessionMessage::Writer {
            writer,
            event: Box::new(SessionMessage::WorldAuthoritative(true)),
        };
        let ready = if let Some(connection) = attended {
            SessionMessage::Attended {
                connection,
                event: Box::new(ready),
            }
        } else {
            ready
        };
        actor.handle(ready).await;
        assert!(actor.state.upstream_connected && actor.state.world_authoritative);
        (writer, world)
    }

    #[tokio::test]
    async fn abandoned_writer_registration_cannot_replace_current_writer() {
        let (mut actor, _queued, _lifecycle) = retired_worker_dispatch_fixture();
        let (current, world) = establish_fixture_upstream_writer(&mut actor, None).await;
        let owner = *actor.ownership_state.borrow();
        let abandoned = actor.writer_sessions.allocate().unwrap();
        let (committed, receiver) = tokio::sync::oneshot::channel();
        drop(receiver);
        actor
            .handle(SessionMessage::RegisterWriter {
                writer: abandoned,
                committed,
            })
            .await;
        assert_eq!(actor.writer_sessions.current(), Some(current));
        assert_eq!(actor.world_generation, world);
        assert_eq!(*actor.ownership_state.borrow(), owner);
        assert!(actor.state.upstream_connected && actor.state.world_authoritative);
        let (replacement, replacement_world) =
            establish_fixture_upstream_writer(&mut actor, None).await;
        assert_ne!(replacement, current);
        assert_ne!(replacement_world, world);
    }

    #[tokio::test]
    async fn unattended_writer_registration_cannot_replace_attached_player_writer() {
        let (mut actor, _queued) = queued_manual_handoff_stop_fixture().await;
        actor
            .handle(SessionMessage::PlayerAttached { connection: 11 })
            .await;
        assert!(actor.state.player.is_current(11));
        let (current, world) = establish_fixture_upstream_writer(&mut actor, Some(11)).await;
        let owner = *actor.ownership_state.borrow();
        let unattended = actor.writer_sessions.allocate().unwrap();
        let (committed, receiver) = tokio::sync::oneshot::channel();
        actor
            .handle(SessionMessage::RegisterWriter {
                writer: unattended,
                committed,
            })
            .await;
        assert!(
            receiver.await.is_err(),
            "unattended writer cannot register while actual player attached"
        );
        assert_eq!(actor.writer_sessions.current(), Some(current));
        assert_eq!(actor.world_generation, world);
        assert_eq!(*actor.ownership_state.borrow(), owner);
        assert!(actor.state.upstream_connected && actor.state.world_authoritative);
        let (replacement, replacement_world) =
            establish_fixture_upstream_writer(&mut actor, Some(11)).await;
        assert_ne!(replacement, current);
        assert_ne!(replacement_world, world);
    }

    #[tokio::test]
    async fn delayed_old_writer_teardown_cannot_clear_replacement_world() {
        let (mut actor, _queued, _lifecycle) = retired_worker_dispatch_fixture();
        let (old, old_world) = establish_fixture_upstream_writer(&mut actor, None).await;
        let old_teardown = SessionMessage::Writer {
            writer: old,
            event: Box::new(SessionMessage::UpstreamConnected(false)),
        };
        let (current, current_world) = establish_fixture_upstream_writer(&mut actor, None).await;
        assert_ne!(current_world, old_world);
        assert_ne!(current, old);
        let current_owner = *actor.ownership_state.borrow();
        actor.handle(old_teardown).await;
        assert!(actor.state.upstream_connected && actor.state.world_authoritative);
        assert_eq!(actor.world_generation, current_world);
        assert_eq!(*actor.ownership_state.borrow(), current_owner);
        assert_eq!(actor.writer_sessions.current(), Some(current));
        actor
            .handle(SessionMessage::Writer {
                writer: current,
                event: Box::new(SessionMessage::UpstreamConnected(false)),
            })
            .await;
        assert!(!actor.state.upstream_connected);
        assert_eq!(actor.writer_sessions.current(), None);
    }

    #[tokio::test]
    async fn delayed_old_writer_transfer_cannot_fence_replacement_world() {
        let (mut actor, _queued, _lifecycle) = retired_worker_dispatch_fixture();
        let (old, old_world) = establish_fixture_upstream_writer(&mut actor, None).await;
        let (committed, ack) = tokio::sync::oneshot::channel();
        let old_transfer = SessionMessage::Writer {
            writer: old,
            event: Box::new(SessionMessage::WorldTransition {
                hold_for_server: true,
                committed,
            }),
        };
        let (current, new_world) = establish_fixture_upstream_writer(&mut actor, None).await;
        assert_ne!(new_world, old_world);
        let owner = *actor.ownership_state.borrow();
        actor.handle(old_transfer).await;
        assert!(ack.await.is_err());
        assert!(!actor.state.world_transfer_held);
        assert_eq!(actor.world_generation, new_world);
        assert_eq!(*actor.ownership_state.borrow(), owner);
        let (committed, ack) = tokio::sync::oneshot::channel();
        actor
            .handle(SessionMessage::RegisterWriter {
                writer: old,
                committed,
            })
            .await;
        assert!(
            ack.await.is_err(),
            "stale registration cannot replace current writer"
        );
        let (committed, ack) = tokio::sync::oneshot::channel();
        actor
            .handle(SessionMessage::Writer {
                writer: current,
                event: Box::new(SessionMessage::WorldTransition {
                    hold_for_server: true,
                    committed,
                }),
            })
            .await;
        assert_ne!(ack.await.unwrap().1, new_world);
        assert_eq!(actor.writer_sessions.current(), Some(current));
    }

    #[tokio::test]
    async fn old_queued_movement_cannot_be_rebound_after_replacement_world() {
        let (mut actor, mut queued, _lifecycle) = retired_worker_dispatch_fixture();
        let (old, first_world) = establish_fixture_upstream_writer(&mut actor, None).await;
        let owner = *actor.ownership_state.borrow();
        let worker = Some(WorkerGeneration(1));
        let lifecycle = WorkerLifecycle::Ready(WorkerGeneration(1));
        actor
            .handle(SessionMessage::Worker(WorkerToProxy::Movement {
                movement: MovementId(1),
                epoch: owner.movement_epoch,
                destination: Vec3::new(1., 2., 3.),
            }))
            .await;
        let first = queued.try_recv().expect("actual old queued action");
        assert!(first.is_current_for_writer(owner, first_world, lifecycle, worker, old, Some(old)));
        let (replacement, replacement_world) =
            establish_fixture_upstream_writer(&mut actor, None).await;
        let current = *actor.ownership_state.borrow();
        assert!(!first.is_current_for_writer(
            current,
            replacement_world,
            lifecycle,
            worker,
            replacement,
            Some(replacement)
        ));
        assert!(
            !first.is_current_for_writer(
                owner,
                first_world,
                lifecycle,
                worker,
                old,
                Some(replacement)
            ),
            "same owner/world cannot bypass explicit writer identity"
        );
        actor
            .handle(SessionMessage::Worker(WorkerToProxy::Movement {
                movement: MovementId(2),
                epoch: current.movement_epoch,
                destination: Vec3::new(4., 5., 6.),
            }))
            .await;
        let second = queued.try_recv().expect("actual current queued action");
        assert!(second.is_current_for_writer(
            current,
            replacement_world,
            lifecycle,
            worker,
            replacement,
            Some(replacement)
        ));
    }

    #[tokio::test]
    async fn queued_bot_movement_is_rejected_after_takeover_or_world_transition() {
        let (_, rx) = mpsc::channel(8);
        let (worker_tx, _worker_rx) = mpsc::channel(8);
        let (upstream_tx, mut upstream_rx) = mpsc::channel(8);
        let (supervisor_tx, _supervisor_rx) = mpsc::channel(8);
        let mut actor = ConfiguredSessionActor {
            worker_lifecycle: test_worker_lifecycle(Some(WorkerGeneration::ZERO)),
            state: ConfiguredSessionState::new(
                AccountId(1),
                LaneId(1),
                Some(WorkerGeneration::ZERO),
            ),
            rx,
            worker_tx: Some(worker_tx),
            upstream_tx,
            supervisor_tx,
            diagnostics: test_diagnostics(),
            assistance_armed: tokio::sync::watch::channel(false).0,
            ownership_state: tokio::sync::watch::channel(
                crate::ownership::AccountOwnership::default().snapshot(),
            )
            .0,
            movement_gate: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            manual_input_revision: ManualInputRevision::default(),
            writer_sessions: test_writer_sessions(),
            admission_receipts: ReceiptAdmissionLedger::default(),
            world_generation: 1,
            movement_sequence: 0,
            last_worker_movement_sequence: None,
        };
        actor.state.ownership.player_attached_bot_on();
        let first_epoch = actor.state.ownership.snapshot().movement_epoch;
        actor
            .handle_fixture(SessionMessage::Worker(WorkerToProxy::Movement {
                movement: MovementId(1),
                epoch: first_epoch,
                destination: Vec3::new(1.0, 2.0, 3.0),
            }))
            .await;
        let queued = upstream_rx.recv().await.expect("bot movement should queue");
        assert!(queued.is_current(actor.state.ownership.snapshot(), actor.world_generation));
        let mut last_sequence = None;
        assert!(queued.is_new_sequence(&mut last_sequence));
        assert!(!queued.is_new_sequence(&mut last_sequence));
        actor
            .handle_fixture(SessionMessage::Worker(WorkerToProxy::Movement {
                movement: MovementId(1),
                epoch: first_epoch,
                destination: Vec3::new(1.5, 2.0, 3.0),
            }))
            .await;
        assert!(upstream_rx.try_recv().is_err());

        actor.state.ownership.player_movement_takeover();
        assert!(!queued.is_current(actor.state.ownership.snapshot(), actor.world_generation));

        let ticket = actor.state.ownership.begin(ControlMode::Bot);
        assert!(actor.state.ownership.commit(ticket));
        let current_epoch = actor.state.ownership.snapshot().movement_epoch;
        actor
            .handle_fixture(SessionMessage::Worker(WorkerToProxy::Movement {
                movement: MovementId(2),
                epoch: current_epoch,
                destination: Vec3::new(4.0, 5.0, 6.0),
            }))
            .await;
        let queued_before_world_change = upstream_rx
            .recv()
            .await
            .expect("second bot movement should queue");
        let (committed, receiver) = tokio::sync::oneshot::channel();
        actor
            .handle_fixture(SessionMessage::WorldTransition {
                hold_for_server: false,
                committed,
            })
            .await;
        let (fenced_epoch, fenced_world_generation) =
            receiver.await.expect("world movement fence should commit");
        assert_ne!(fenced_epoch, current_epoch);
        assert!(
            !queued_before_world_change
                .is_current(actor.state.ownership.snapshot(), fenced_world_generation)
        );
        let current_owner = actor.state.ownership.snapshot();
        let stale_world_dispatch = GameplayDispatch::BotAction {
            writer: actor.writer_sessions.current().unwrap(),
            admission: None,
            command: GameplayCommand::StopMovement,
            action_id: None,
            owned_stop_scope: None,
            generation: current_owner.generation,
            movement_epoch: current_owner.movement_epoch,
            sequence: 3,
            world_generation: 1,
        };
        assert!(!stale_world_dispatch.is_current(current_owner, fenced_world_generation));
    }

    #[tokio::test]
    async fn official_transfer_holds_worker_actions_until_authoritative_arrival() {
        use wow_domain::{
            ActionId, PlanOrigin, SendableAction, TaskId, ValidatedAction, ValidityStamp,
        };
        let (_, rx) = mpsc::channel(8);
        let (worker_tx, mut worker_rx) = mpsc::channel(16);
        let (upstream_tx, mut upstream_rx) = mpsc::channel(8);
        let (supervisor_tx, _supervisor_rx) = mpsc::channel(8);
        let worker = WorkerGeneration::ZERO;
        let mut state = ConfiguredSessionState::new(AccountId(1), LaneId(1), Some(worker));
        state.ownership.player_attached_bot_on();
        let mut actor = ConfiguredSessionActor {
            worker_lifecycle: test_worker_lifecycle(state.worker),
            state,
            rx,
            worker_tx: Some(worker_tx),
            upstream_tx,
            supervisor_tx,
            diagnostics: test_diagnostics(),
            assistance_armed: tokio::sync::watch::channel(false).0,
            ownership_state: tokio::sync::watch::channel(
                crate::ownership::AccountOwnership::default().snapshot(),
            )
            .0,
            movement_gate: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            manual_input_revision: ManualInputRevision::default(),
            writer_sessions: test_writer_sessions(),
            admission_receipts: ReceiptAdmissionLedger::default(),
            world_generation: 1,
            movement_sequence: 0,
            last_worker_movement_sequence: None,
        };
        let action = |id, owner: crate::ownership::OwnershipSnapshot| {
            SessionMessage::Worker(WorkerToProxy::Action(SendableAction::from_validated(
                ValidatedAction {
                    id: ActionId(id),
                    task: TaskId(1),
                    origin: PlanOrigin::SystemPolicy,
                    stamp: ValidityStamp {
                        worker,
                        ownership: owner.generation,
                        movement: owner.movement_epoch,
                        ..ValidityStamp::default()
                    },
                    command: GameplayCommand::Cast {
                        spell: 7,
                        target: None,
                    },
                },
            )))
        };
        let before = actor.state.ownership.snapshot();
        actor.handle_fixture(action(1, before)).await;
        let queued = upstream_rx.try_recv().expect("an ordinary cast was queued");
        let _ = worker_rx.try_recv();

        let (committed, receiver) = tokio::sync::oneshot::channel();
        actor
            .handle_fixture(SessionMessage::WorldTransition {
                hold_for_server: true,
                committed,
            })
            .await;
        let (_, generation) = receiver.await.unwrap();
        let after = actor.state.ownership.snapshot();
        assert!(!queued.is_current(after, generation));
        assert!(matches!(
            worker_rx.try_recv(),
            Ok(ProxyToWorker::OwnershipChanged(owner)) if !owner.bot_allowed && owner.world_transfer_held
        ));
        actor.handle_fixture(action(2, after)).await;
        assert!(matches!(
            worker_rx.try_recv(),
            Ok(ProxyToWorker::ActionResult {
                result: ActionTransportResult::Rejected { .. },
                ..
            })
        ));
        actor
            .handle_fixture(SessionMessage::Worker(WorkerToProxy::Movement {
                movement: MovementId(1),
                epoch: after.movement_epoch,
                destination: Vec3::new(1.0, 2.0, 3.0),
            }))
            .await;
        assert!(upstream_rx.try_recv().is_err());
        actor
            .handle_fixture(SessionMessage::WorldTransferReady {
                world: generation.wrapping_sub(1),
            })
            .await;
        assert!(actor.state.world_transfer_held);
        assert!(worker_rx.try_recv().is_err());
        actor
            .handle_fixture(SessionMessage::WorldTransferReady { world: generation })
            .await;
        assert!(matches!(
            worker_rx.try_recv(),
            Ok(ProxyToWorker::OwnershipChanged(owner)) if owner.bot_allowed && !owner.world_transfer_held
        ));
        actor.handle_fixture(action(3, before)).await;
        assert!(
            upstream_rx.try_recv().is_err(),
            "old worker action after arrival"
        );
        actor.handle_fixture(action(4, after)).await;
        assert!(
            upstream_rx
                .try_recv()
                .unwrap()
                .is_current(after, generation)
        );
    }

    #[derive(Clone, Copy)]
    enum HandoffInput {
        Movement,
        Cast,
        Talent,
    }

    #[tokio::test]
    async fn manual_input_fence_precedes_busy_worker_notification() {
        for input in [
            HandoffInput::Movement,
            HandoffInput::Cast,
            HandoffInput::Talent,
        ] {
            assert_handoff_fence_precedes_busy_worker_notification(input).await;
        }
    }

    async fn assert_handoff_fence_precedes_busy_worker_notification(input: HandoffInput) {
        let (_, rx) = mpsc::channel(8);
        let (worker_tx, mut worker_rx) = mpsc::channel(1);
        let (upstream_tx, _upstream_rx) = mpsc::channel(8);
        let (supervisor_tx, mut supervisor_rx) = mpsc::channel(8);
        let mut state =
            ConfiguredSessionState::new(AccountId(1), LaneId(1), Some(WorkerGeneration::ZERO));
        state.player.bot_on();
        state.upstream_connected = true;
        state.ownership.player_attached_bot_on();
        let (ownership_state, ownership_rx) =
            tokio::sync::watch::channel(state.ownership.snapshot());
        let (assistance_armed, assistance_rx) = tokio::sync::watch::channel(true);
        worker_tx
            .try_send(ProxyToWorker::SessionState {
                connected: true,
                in_world: true,
            })
            .unwrap();
        let mut actor = ConfiguredSessionActor {
            worker_lifecycle: test_worker_lifecycle(state.worker),
            state,
            rx,
            worker_tx: Some(worker_tx),
            upstream_tx,
            supervisor_tx,
            diagnostics: test_diagnostics(),
            assistance_armed,
            ownership_state,
            movement_gate: Default::default(),
            manual_input_revision: ManualInputRevision::default(),
            writer_sessions: test_writer_sessions(),
            admission_receipts: ReceiptAdmissionLedger::default(),
            world_generation: 1,
            movement_sequence: 0,
            last_worker_movement_sequence: None,
        };
        let at = Instant::now();
        let (committed, ack) = tokio::sync::oneshot::channel();
        let handoff = tokio::spawn(async move {
            let input = match input {
                HandoffInput::Movement => SessionMessage::PlayerMovement {
                    at,
                    committed,
                    airborne: None,
                },
                HandoffInput::Cast => SessionMessage::PlayerCast { at, committed },
                HandoffInput::Talent => SessionMessage::PlayerTalentInput { at, committed },
            };
            actor.handle_fixture(input).await;
            actor
        });
        tokio::time::timeout(Duration::from_secs(1), ack)
            .await
            .unwrap()
            .unwrap();
        assert!(ownership_rx.borrow().permits(ClientKind::Player));
        assert!(!ownership_rx.borrow().permits(ClientKind::Bot));
        assert!(*assistance_rx.borrow());
        // Drain the deliberately busy worker only after the player is acknowledged.
        assert!(matches!(
            worker_rx.recv().await,
            Some(ProxyToWorker::SessionState { .. })
        ));
        if matches!(input, HandoffInput::Talent) {
            assert!(matches!(
                worker_rx.recv().await,
                Some(ProxyToWorker::Observation(observation))
                    if matches!(*observation, ProtocolObservation::PlayerTalentInput)
            ));
        }
        assert!(
            matches!(worker_rx.recv().await, Some(ProxyToWorker::OwnershipChanged(owner)) if !owner.bot_allowed)
        );
        assert!(
            matches!(supervisor_rx.recv().await, Some(SupervisorCommand::UpdatePause { set, .. }) if set.contains(PauseReasons::PLAYER_CONTROL))
        );
        let mut actor = handoff.await.unwrap();
        let generation = actor.state.ownership.snapshot().generation;
        let held_at = at + Duration::from_millis(1750);
        actor
            .handle_fixture(SessionMessage::PlayerMovementContinued {
                at: held_at,
                generation,
            })
            .await;
        actor
            .handle_fixture(SessionMessage::Tick(at + Duration::from_secs(2)))
            .await;
        assert!(!actor.state.ownership.snapshot().bot_allowed());
        assert!(supervisor_rx.try_recv().is_err());
        actor
            .handle_fixture(SessionMessage::Tick(held_at + Duration::from_secs(2)))
            .await;
        assert!(actor.state.ownership.snapshot().bot_allowed());
        assert!(
            matches!(supervisor_rx.try_recv(), Ok(SupervisorCommand::UpdatePause { clear, .. }) if clear.contains(PauseReasons::PLAYER_CONTROL))
        );
    }

    #[tokio::test]
    async fn saturated_upstream_does_not_block_manual_takeover() {
        use wow_domain::{
            ActionId, PlanOrigin, SendableAction, TaskId, ValidatedAction, ValidityStamp,
        };
        for explicit_off in [false, true] {
            let (session_tx, rx) = mpsc::channel(8);
            let (worker_tx, mut worker_rx) = mpsc::channel(8);
            let (upstream_tx, mut upstream_rx) = mpsc::channel(1);
            let (supervisor_tx, mut supervisor_rx) = mpsc::channel(8);
            let worker = WorkerGeneration::ZERO;
            let mut state = ConfiguredSessionState::new(AccountId(1), LaneId(1), Some(worker));
            state.world_authoritative = true;
            state.observed_character = Some(wow_domain::EntityId(1));
            state.observed_player_map = Some(1);
            state.player.bot_on();
            state.ownership.player_attached_bot_on();
            let owner = state.ownership.snapshot();
            let (ownership_state, ownership_rx) = tokio::sync::watch::channel(owner);
            let actor = ConfiguredSessionActor {
                worker_lifecycle: test_worker_lifecycle(state.worker),
                state,
                rx,
                worker_tx: Some(worker_tx),
                upstream_tx,
                supervisor_tx,
                diagnostics: test_diagnostics(),
                assistance_armed: tokio::sync::watch::channel(true).0,
                ownership_state,
                movement_gate: Default::default(),
                manual_input_revision: ManualInputRevision::default(),
                writer_sessions: test_writer_sessions(),
                admission_receipts: ReceiptAdmissionLedger::default(),
                world_generation: 1,
                movement_sequence: 0,
                last_worker_movement_sequence: None,
            };
            // Model the bridge that is about to wait for the handoff before
            // consuming upstream dispatches. Leave its queue full until ack.
            let movement = |id| {
                SessionMessage::Worker(WorkerToProxy::Movement {
                    movement: MovementId(id),
                    epoch: owner.movement_epoch,
                    destination: Vec3::new(100., 0., 0.),
                })
            };
            let task = tokio::spawn(actor.run());
            session_tx.send(movement(1)).await.unwrap();
            session_tx.send(movement(2)).await.unwrap();
            session_tx
                .send(SessionMessage::Worker(WorkerToProxy::StopMovement {
                    movement: MovementId(3),
                    epoch: owner.movement_epoch,
                }))
                .await
                .unwrap();
            session_tx
                .send(SessionMessage::Worker(WorkerToProxy::Action(
                    SendableAction::from_validated(ValidatedAction {
                        id: ActionId(9),
                        task: TaskId(1),
                        origin: PlanOrigin::SystemPolicy,
                        stamp: ValidityStamp {
                            worker,
                            ownership: owner.generation,
                            movement: owner.movement_epoch,
                            ..ValidityStamp::default()
                        },
                        command: GameplayCommand::StopMovement,
                    }),
                )))
                .await
                .unwrap();
            if explicit_off {
                let (committed, ack) = tokio::sync::oneshot::channel();
                session_tx
                    .send(SessionMessage::BotOff {
                        committed: Some(committed),
                    })
                    .await
                    .unwrap();
                let outcome = tokio::time::timeout(Duration::from_secs(1), ack)
                    .await
                    .expect("explicit pause must not wait for queue capacity")
                    .unwrap();
                assert!(outcome.manual_committed);
                assert!(
                    !outcome.stop_queued,
                    "full queue does not prove a stop admission"
                );
                // Below, the original queued movement is still the only
                // entry; no new handoff stop or physical completion is proved.
            } else {
                let (committed, ack) = tokio::sync::oneshot::channel();
                session_tx
                    .send(SessionMessage::PlayerMovement {
                        airborne: None,
                        at: Instant::now(),
                        committed,
                    })
                    .await
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(1), ack)
                    .await
                    .expect("human input must not wait for queue capacity")
                    .unwrap();
            }
            let manual = *ownership_rx.borrow();
            assert!(manual.permits(ClientKind::Player));
            assert!(!manual.permits(ClientKind::Bot));
            let stale = upstream_rx.try_recv().expect("original queued movement");
            assert!(!stale.is_current(manual, 1));
            assert!(
                upstream_rx.try_recv().is_err(),
                "overflow dispatches must not be queued"
            );
            assert!(matches!(
                worker_rx.try_recv(),
                Ok(ProxyToWorker::ActionResult {
                    action: ActionId(9),
                    result: ActionTransportResult::Rejected { .. },
                    ..
                })
            ));
            assert!(matches!(
                supervisor_rx.recv().await,
                Some(SupervisorCommand::UpdatePause { set, .. })
                    if set.contains(PauseReasons::PLAYER_CONTROL)
            ));
            session_tx.send(SessionMessage::Shutdown).await.unwrap();
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn manual_handoffs_wait_for_inflight_movement_write_gate() {
        for input in [
            HandoffInput::Movement,
            HandoffInput::Cast,
            HandoffInput::Talent,
        ] {
            assert_handoff_waits_for_inflight_write(input).await;
        }
    }

    async fn assert_handoff_waits_for_inflight_write(input: HandoffInput) {
        let (_, rx) = mpsc::channel(8);
        let (worker_tx, mut worker_rx) = mpsc::channel(8);
        let (upstream_tx, _upstream_rx) = mpsc::channel(8);
        let (supervisor_tx, _supervisor_rx) = mpsc::channel(8);
        let mut state =
            ConfiguredSessionState::new(AccountId(1), LaneId(1), Some(WorkerGeneration::ZERO));
        state.ownership.player_attached_bot_on();
        let movement_gate = std::sync::Arc::new(tokio::sync::Mutex::new(()));
        let mut actor = ConfiguredSessionActor {
            worker_lifecycle: test_worker_lifecycle(state.worker),
            state,
            rx,
            worker_tx: Some(worker_tx),
            upstream_tx,
            supervisor_tx,
            diagnostics: test_diagnostics(),
            assistance_armed: tokio::sync::watch::channel(true).0,
            ownership_state: tokio::sync::watch::channel(
                crate::ownership::AccountOwnership::default().snapshot(),
            )
            .0,
            movement_gate: movement_gate.clone(),
            manual_input_revision: ManualInputRevision::default(),
            writer_sessions: test_writer_sessions(),
            admission_receipts: ReceiptAdmissionLedger::default(),
            world_generation: 1,
            movement_sequence: 0,
            last_worker_movement_sequence: None,
        };
        let held_write = movement_gate.lock_owned().await;
        let (committed, mut receiver) = tokio::sync::oneshot::channel();
        let handoff = tokio::spawn(async move {
            let at = Instant::now();
            let input = match input {
                HandoffInput::Movement => SessionMessage::PlayerMovement {
                    at,
                    committed,
                    airborne: None,
                },
                HandoffInput::Cast => SessionMessage::PlayerCast { at, committed },
                HandoffInput::Talent => SessionMessage::PlayerTalentInput { at, committed },
            };
            actor.handle_fixture(input).await;
            actor.state.ownership.snapshot()
        });

        tokio::task::yield_now().await;
        assert!(receiver.try_recv().is_err());
        drop(held_write);

        tokio::time::timeout(Duration::from_secs(1), receiver)
            .await
            .expect("handoff should finish after the in-flight write")
            .expect("handoff commit should be sent");
        let owner = handoff.await.expect("session actor task should finish");
        assert!(!owner.bot_allowed());
        if matches!(input, HandoffInput::Talent) {
            assert!(matches!(
                worker_rx.try_recv(),
                Ok(ProxyToWorker::Observation(value))
                    if matches!(*value, ProtocolObservation::PlayerTalentInput)
            ));
        }
    }

    #[tokio::test]
    async fn stale_or_wrong_target_handoff_cannot_clear_player_pause() {
        for connected in [false, true] {
            let (_, rx) = mpsc::channel(8);
            let (upstream_tx, _upstream_rx) = mpsc::channel(8);
            let (supervisor_tx, mut supervisor_rx) = mpsc::channel(8);
            let mut state = ConfiguredSessionState::new(AccountId(1), LaneId(1), None);
            let now = Instant::now();
            state.ownership.player_attached_manual_off();
            state.player.bot_on();
            state.player.moved(now);
            let stale = state.ownership.begin(ControlMode::Bot);
            let manual = state.ownership.begin(ControlMode::Manual);
            state.upstream_connected = connected;
            let idle_deadline = now + state.player.idle_window;
            let current = state.ownership.snapshot();
            let mut actor = ConfiguredSessionActor {
                worker_lifecycle: test_worker_lifecycle(state.worker),
                state,
                rx,
                worker_tx: None,
                upstream_tx,
                supervisor_tx,
                diagnostics: test_diagnostics(),
                assistance_armed: tokio::sync::watch::channel(false).0,
                ownership_state: tokio::sync::watch::channel(current).0,
                movement_gate: Default::default(),
                manual_input_revision: ManualInputRevision::default(),
                writer_sessions: test_writer_sessions(),
                admission_receipts: ReceiptAdmissionLedger::default(),
                world_generation: 1,
                movement_sequence: 0,
                last_worker_movement_sequence: None,
            };
            assert!(actor.state.player.should_resume(idle_deadline));
            for ticket in [stale, manual] {
                assert!(
                    !actor
                        .finish_bot_handoff(ticket, idle_deadline)
                        .await
                        .unwrap()
                );
                assert_eq!(actor.state.ownership.snapshot(), current);
                assert!(actor.state.player.should_resume(idle_deadline));
                assert!(matches!(
                    supervisor_rx.try_recv(),
                    Err(mpsc::error::TryRecvError::Empty)
                ));
            }
            assert!(actor.state.ownership.commit(manual));
            let committed = actor.state.ownership.snapshot();
            assert!(
                !actor
                    .finish_bot_handoff(stale, idle_deadline)
                    .await
                    .unwrap()
            );
            assert_eq!(actor.state.ownership.snapshot(), committed);
            assert!(committed.permits(ClientKind::Player));
            assert!(!committed.bot_allowed());
            assert!(matches!(
                supervisor_rx.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
        }
    }

    #[tokio::test]
    async fn bot_enable_never_commits_without_successful_pause_clear() {
        let (_, rx) = mpsc::channel(8);
        let (worker_tx, mut worker_rx) = mpsc::channel(8);
        let (upstream_tx, _upstream_rx) = mpsc::channel(8);
        let (supervisor_tx, supervisor_rx) = mpsc::channel(8);
        drop(supervisor_rx);
        let mut state =
            ConfiguredSessionState::new(AccountId(1), LaneId(1), Some(WorkerGeneration::ZERO));
        state.player.enter_attended_manual();
        state.ownership.player_attached_manual_off();
        state.upstream_connected = true;
        let (ownership_state, ownership_rx) =
            tokio::sync::watch::channel(state.ownership.snapshot());
        let mut actor = ConfiguredSessionActor {
            worker_lifecycle: test_worker_lifecycle(state.worker),
            state,
            rx,
            worker_tx: Some(worker_tx),
            upstream_tx,
            supervisor_tx,
            diagnostics: test_diagnostics(),
            assistance_armed: tokio::sync::watch::channel(false).0,
            ownership_state,
            movement_gate: Default::default(),
            manual_input_revision: ManualInputRevision::default(),
            writer_sessions: test_writer_sessions(),
            admission_receipts: ReceiptAdmissionLedger::default(),
            world_generation: 1,
            movement_sequence: 0,
            last_worker_movement_sequence: None,
        };
        let prior = *ownership_rx.borrow();
        let (committed, reply) = tokio::sync::oneshot::channel();
        actor
            .handle_fixture(SessionMessage::BotOn {
                committed: Some(committed),
            })
            .await;
        assert!(!reply.await.unwrap());
        let after = *ownership_rx.borrow();
        assert!(!after.bot_allowed());
        assert!(after.permits(ClientKind::Player));
        assert_ne!(prior.movement_epoch, after.movement_epoch);
        for _ in 0..2 {
            assert!(matches!(
                worker_rx.recv().await,
                Some(ProxyToWorker::OwnershipChanged(owner)) if !owner.bot_allowed
            ));
        }
        assert!(worker_rx.try_recv().is_err());

        // A new, explicit request can succeed when the existing delivery path
        // is available again, not merely because the previous attempt began.
        let (supervisor_tx, mut supervisor_rx) = mpsc::channel(8);
        actor.supervisor_tx = supervisor_tx;
        assert!(actor.enable_bot_control(true).await);
        assert!(matches!(
            supervisor_rx.try_recv(),
            Ok(SupervisorCommand::UpdatePause { clear, .. }) if clear.contains(PauseReasons::PLAYER_CONTROL)
        ));
        assert!(ownership_rx.borrow().bot_allowed());
        assert!(!actor.state.player.idle_resume_armed);
        assert!(matches!(
            worker_rx.recv().await,
            Some(ProxyToWorker::OwnershipChanged(owner)) if !owner.bot_allowed
        ));
        assert!(matches!(
            worker_rx.recv().await,
            Some(ProxyToWorker::OwnershipChanged(owner)) if owner.bot_allowed
        ));
    }

    #[tokio::test]
    async fn bot_on_is_rejected_when_account_has_no_worker() {
        let (_, rx) = mpsc::channel(8);
        let (upstream_tx, _upstream_rx) = mpsc::channel(8);
        let (supervisor_tx, _supervisor_rx) = mpsc::channel(8);
        let (committed, result) = tokio::sync::oneshot::channel();
        let initial_owner = crate::ownership::AccountOwnership::default().snapshot();
        let mut actor = ConfiguredSessionActor {
            worker_lifecycle: test_worker_lifecycle(None),
            state: ConfiguredSessionState::new(AccountId(1), LaneId(1), None),
            rx,
            worker_tx: None,
            upstream_tx,
            supervisor_tx,
            diagnostics: test_diagnostics(),
            assistance_armed: tokio::sync::watch::channel(false).0,
            ownership_state: tokio::sync::watch::channel(initial_owner).0,
            movement_gate: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            manual_input_revision: ManualInputRevision::default(),
            writer_sessions: test_writer_sessions(),
            admission_receipts: ReceiptAdmissionLedger::default(),
            world_generation: 1,
            movement_sequence: 0,
            last_worker_movement_sequence: None,
        };
        actor
            .handle_fixture(SessionMessage::BotOn {
                committed: Some(committed),
            })
            .await;
        assert!(!result.await.unwrap());
        assert_eq!(actor.state.ownership.snapshot(), initial_owner);
    }

    #[tokio::test]
    async fn manual_takeover_preempts_short_and_long_routes_and_stale_stops() {
        for destination in [Vec3::new(5.0, 0.0, 0.0), Vec3::new(500.0, 0.0, 0.0)] {
            let (_, rx) = mpsc::channel(8);
            let (worker_tx, _worker_rx) = mpsc::channel(8);
            let (upstream_tx, mut upstream_rx) = mpsc::channel(8);
            let (supervisor_tx, _supervisor_rx) = mpsc::channel(8);
            let mut state =
                ConfiguredSessionState::new(AccountId(1), LaneId(1), Some(WorkerGeneration::ZERO));
            state.world_authoritative = true;
            state.upstream_connected = true;
            state.observed_character = Some(wow_domain::EntityId(7));
            state.observed_player_map = Some(0);
            state.player.bot_on();
            state.ownership.player_attached_bot_on();
            let initial_owner = state.ownership.snapshot();
            let (ownership_state, ownership_rx) = tokio::sync::watch::channel(initial_owner);
            let manual_input_revision = ManualInputRevision::default();
            let mut actor = ConfiguredSessionActor {
                worker_lifecycle: test_worker_lifecycle(state.worker),
                state,
                rx,
                worker_tx: Some(worker_tx),
                upstream_tx,
                supervisor_tx,
                diagnostics: test_diagnostics(),
                assistance_armed: tokio::sync::watch::channel(true).0,
                ownership_state,
                movement_gate: std::sync::Arc::new(tokio::sync::Mutex::new(())),
                manual_input_revision: manual_input_revision.clone(),
                writer_sessions: test_writer_sessions(),
                admission_receipts: ReceiptAdmissionLedger::default(),
                world_generation: 1,
                movement_sequence: 0,
                last_worker_movement_sequence: None,
            };

            // Bot queues a MoveTo and a StopMovement while running.
            actor
                .handle_fixture(SessionMessage::Worker(WorkerToProxy::Movement {
                    movement: MovementId(1),
                    epoch: initial_owner.movement_epoch,
                    destination,
                }))
                .await;
            let queued_move = upstream_rx.recv().await.expect("queued bot move");
            actor
                .handle_fixture(SessionMessage::Worker(WorkerToProxy::StopMovement {
                    movement: MovementId(2),
                    epoch: initial_owner.movement_epoch,
                }))
                .await;
            let queued_stop = upstream_rx.recv().await.expect("queued bot stop");
            assert!(queued_move.is_current(*ownership_rx.borrow(), actor.world_generation));
            assert!(queued_stop.is_current(*ownership_rx.borrow(), actor.world_generation));

            // Manual takeover commits immediately and fences both queued bot commands.
            let t0 = Instant::now();
            let (committed, ack) = tokio::sync::oneshot::channel();
            actor
                .handle_fixture(SessionMessage::PlayerMovement {
                    at: t0,
                    airborne: None,
                    committed,
                })
                .await;
            ack.await.expect("manual takeover must commit");
            let manual_owner = *ownership_rx.borrow();
            assert!(manual_owner.permits(ClientKind::Player));
            assert!(!manual_owner.permits(ClientKind::Bot));
            assert!(!queued_move.is_current(manual_owner, actor.world_generation));
            assert!(!queued_stop.is_current(manual_owner, actor.world_generation));

            // A stale ProxyHandoffStop from the first manual frame is invalidated
            // by a subsequent manual movement input (manual continuation).
            let handoff_stop = GameplayDispatch::proxy_handoff_stop(
                manual_input_revision.stamp(manual_owner),
                actor.world_generation,
                wow_domain::EntityId(7),
                0,
            )
            .expect("handoff stop");
            assert!(handoff_stop.is_current(
                manual_input_revision.stamp(manual_owner),
                actor.world_generation
            ));
            let (committed2, ack2) = tokio::sync::oneshot::channel();
            actor
                .handle_fixture(SessionMessage::PlayerMovement {
                    at: t0 + std::time::Duration::from_millis(200),
                    airborne: None,
                    committed: committed2,
                })
                .await;
            ack2.await.expect("manual continuation must commit");
            let continued_owner = *ownership_rx.borrow();
            assert!(continued_owner.permits(ClientKind::Player));
            assert!(!continued_owner.permits(ClientKind::Bot));
            assert_eq!(continued_owner.generation, manual_owner.generation);
            assert_eq!(continued_owner.movement_epoch, manual_owner.movement_epoch);
            assert!(!handoff_stop.is_current(
                manual_input_revision.stamp(continued_owner),
                actor.world_generation
            ));
        }
    }

    #[tokio::test]
    async fn finish_bot_handoff_does_not_hold_movement_gate_across_supervisor_io() {
        let (_, rx) = mpsc::channel(8);
        let (worker_tx, _worker_rx) = mpsc::channel(8);
        let (upstream_tx, _upstream_rx) = mpsc::channel(8);
        let (supervisor_tx, mut supervisor_rx) = mpsc::channel(1);
        // Fill supervisor_tx so update_player_pause(false) suspends on channel I/O.
        supervisor_tx
            .send(SupervisorCommand::UpdatePause {
                lane: LaneId(1),
                set: PauseReasons::empty(),
                clear: PauseReasons::empty(),
            })
            .await
            .unwrap();
        let mut state =
            ConfiguredSessionState::new(AccountId(1), LaneId(1), Some(WorkerGeneration::ZERO));
        state.upstream_connected = true;
        state.world_authoritative = true;
        state.player.bot_on();
        state.ownership.player_movement_takeover();
        let owner = state.ownership.snapshot();
        let (ownership_state, _ownership_rx) = tokio::sync::watch::channel(owner);
        let movement_gate = std::sync::Arc::new(tokio::sync::Mutex::new(()));
        let mut actor = ConfiguredSessionActor {
            worker_lifecycle: test_worker_lifecycle(state.worker),
            state,
            rx,
            worker_tx: Some(worker_tx),
            upstream_tx,
            supervisor_tx,
            diagnostics: test_diagnostics(),
            assistance_armed: tokio::sync::watch::channel(true).0,
            ownership_state,
            movement_gate: movement_gate.clone(),
            manual_input_revision: ManualInputRevision::default(),
            writer_sessions: test_writer_sessions(),
            admission_receipts: ReceiptAdmissionLedger::default(),
            world_generation: 1,
            movement_sequence: 0,
            last_worker_movement_sequence: None,
        };
        let ticket = actor.state.ownership.begin(ControlMode::Bot);
        let handoff = tokio::spawn(async move {
            let result = actor.finish_bot_handoff(ticket, Instant::now()).await;
            (result, actor)
        });
        tokio::task::yield_now().await;
        // Player movement writer must still be able to acquire movement_gate immediately.
        let guard = movement_gate
            .try_lock()
            .expect("movement_gate must not be held while awaiting supervisor pause-clear");
        drop(guard);
        let _ = supervisor_rx.recv().await;
        let (result, actor) = handoff.await.unwrap();
        assert!(result.unwrap());
        assert!(actor.state.ownership.snapshot().permits(ClientKind::Bot));
    }
}
