use super::state::{ConfiguredSessionState, ManualAirborneHold, ManualAirborneSample};
use crate::{
    ownership::{ClientKind, ControlMode},
    transport_gate::{authorize, is_explicit_debug_command},
};
use std::time::Instant;
use tokio::sync::mpsc;
use wow_control_proto::{
    ActionTransportResult, OwnershipSnapshot as WireOwnership, ProxyToWorker, SupervisorCommand,
    WorkerToProxy,
};
use wow_domain::{ActionId, GameplayCommand, MovementEpoch, OwnershipGeneration, PauseReasons};
use wow_infra::logging::structured::{DiagnosticLogger, DiagnosticStream};
use wow_state::{LocalMovementPrediction, ProtocolObservation, position::MovementProvenance};

pub enum SessionMessage {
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
        until: Instant,
    },
    BotOn {
        committed: Option<tokio::sync::oneshot::Sender<bool>>,
    },
    BotOff {
        committed: Option<tokio::sync::oneshot::Sender<bool>>,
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
    MovementPrediction {
        world: u64,
        fall_land: bool,
        prediction: LocalMovementPrediction,
    },
    ForgetReconnectMemory {
        committed: tokio::sync::oneshot::Sender<wow_control_proto::MemoryForgetOutcome>,
    },
    Shutdown,
}

#[derive(Clone, Debug)]
pub enum GameplayDispatch {
    Unfenced(GameplayCommand),
    BotAction {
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
        }
    }

    pub fn into_command(self) -> GameplayCommand {
        match self {
            Self::Unfenced(command) | Self::BotAction { command, .. } => command,
        }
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
            } => {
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
            Self::Unfenced(_) => None,
        }
    }

    pub fn is_current(
        &self,
        owner: crate::ownership::OwnershipSnapshot,
        world_generation: u64,
    ) -> bool {
        match self {
            Self::Unfenced(command) => !is_explicit_debug_command(command),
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
    pub world_generation: u64,
    pub movement_sequence: u64,
    pub last_worker_movement_sequence: Option<(wow_domain::WorkerGeneration, u64)>,
}

impl ConfiguredSessionActor {
    async fn lock_movement_gate(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.movement_gate.clone().lock_owned().await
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
        let msg = match msg {
            SessionMessage::Attended { connection, event } => {
                if !self.state.player.is_current(connection) {
                    return false;
                }
                *event
            }
            other => other,
        };
        match msg {
            SessionMessage::Attended { .. } => false,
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
                self.diagnostics.record(
                    DiagnosticStream::ProxySession,
                    self.state.lane,
                    "player_detached",
                    serde_json::json!({
                        "final_connection": final_connection,
                    }),
                );
                if final_connection {
                    self.state.upstream_connected = false;
                    self.state.world_authoritative = false;
                    self.state.world_transfer_held = false;
                    self.clear_manual_airborne();
                    self.state.observed_character = None;
                    self.world_generation = self.world_generation.wrapping_add(1).max(1);
                    self.publish_session_state().await;
                    if self.state.worker_running && !self.state.player.operator_manual_off {
                        self.state.ownership.player_logout_reclaiming(true);
                        self.state.ownership.reconnect();
                    } else {
                        self.state.ownership.player_logout_no_bot();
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
                        });
                    }
                }
                // These inputs have already passed the bridge's validation. Fence
                // local bot output before releasing the human input, regardless
                // of backpressure in the worker or supervisor queues.
                let notification = changed.then(|| self.publish_local_ownership());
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
            SessionMessage::ChannelActivity { until } => {
                self.state.player.block_channel_until(until);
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
                let movement_stopped = committed && self.send_movement_stop();
                tracing::info!(lane=?self.state.lane, committed, generation=?owner.generation, movement_epoch=?owner.movement_epoch, "bot ownership command applied: OFF");
                if !movement_stopped {
                    tracing::warn!(lane=?self.state.lane, "bot ownership is Manual, but the movement stop could not be queued");
                }
                if committed {
                    self.publish_ownership().await;
                }
                if let Some(reply) = reply {
                    let _ = reply.send(committed && movement_stopped);
                }
                false
            }
            SessionMessage::Tick(now) => {
                if self.state.player.should_resume(now)
                    && self.state.upstream_connected
                    && !self.manual_airborne_blocks(now)
                {
                    let _movement_guard = self.lock_movement_gate().await;
                    let ticket = self.state.ownership.begin(ControlMode::Bot);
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
                let changed = self.state.upstream_connected != value;
                self.state.upstream_connected = value;
                if !value {
                    self.state.world_authoritative = false;
                    self.state.world_transfer_held = false;
                    self.clear_manual_airborne();
                    self.state.observed_character = None;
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
                let allowed = self.state.player.count() == 0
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
                self.clear_manual_airborne();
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
                prediction,
                fall_land,
            } => {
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
                    self.observe_manual_airborne_prediction(world, &prediction, fall_land);
                    self.send_worker(ProxyToWorker::observation(
                        ProtocolObservation::MovementPrediction(Box::new(prediction)),
                    ))
                    .await;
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
        }
    }

    fn clear_manual_airborne(&mut self) {
        self.state.manual_airborne = None;
        self.state.manual_airborne_intent = None;
    }

    fn manual_airborne_blocks(&mut self, now: Instant) -> bool {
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
            if let Some(hold) = hold.as_mut()
                && !hold.diagnosed
                && now.saturating_duration_since(hold.started) >= std::time::Duration::from_secs(10)
            {
                hold.diagnosed = true;
                tracing::warn!(lane=?self.state.lane, mover=?hold.sample.mover, map=hold.sample.map, world=hold.sample.world, "manual airborne handoff remains blocked; awaiting actual landing or current write outcome");
            }
        }
        self.state.manual_airborne.is_some() || self.state.manual_airborne_intent.is_some()
    }

    fn observe_manual_airborne_prediction(
        &mut self,
        world: u64,
        prediction: &LocalMovementPrediction,
        fall_land: bool,
    ) {
        use wow_state::position::{has_ground_falling_flag, movement_time_is_newer};
        if prediction.source != MovementProvenance::PlayerPrediction
            || self
                .state
                .observed_character
                .is_some_and(|character| character != prediction.mover)
        {
            return;
        }
        let ProtocolObservation::PlayerPosition {
            position,
            flags,
            client_time,
            ..
        } = &prediction.observation
        else {
            return;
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
                return;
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
                });
            }
        } else if fall_land
            && self.state.manual_airborne.is_some_and(|hold| {
                same_scope(hold) && movement_time_is_newer(*client_time, hold.sample.client_time)
            })
        {
            self.state.manual_airborne = None;
            // Landing is passive; it cannot take control or arm a manual-off window.
            if self.state.player.idle_resume_armed
                && self.state.ownership.snapshot().permits(ClientKind::Player)
            {
                self.state.player.moved(Instant::now());
            }
        } else if !fall_land
            && let Some(hold) = self.state.manual_airborne.as_mut()
            && same_scope(*hold)
            && movement_time_is_newer(*client_time, hold.sample.client_time)
        {
            // An ordinary accepted ground prediction raises the timestamp
            // fence, but is not evidence of an actual FallLand.
            hold.sample.client_time = *client_time;
        }
    }

    fn observe_manual_airborne_server(&mut self, observation: &ProtocolObservation) {
        use wow_state::position::{has_ground_falling_flag, movement_time_is_newer};
        match observation {
            ProtocolObservation::EnteredWorld { character_guid, .. }
            | ProtocolObservation::WorldChanged { character_guid, .. } => {
                self.clear_manual_airborne();
                self.state.observed_character = Some(wow_domain::EntityId(*character_guid));
            }
            ProtocolObservation::LeftWorld => {
                self.clear_manual_airborne();
                self.state.observed_character = None;
            }
            ProtocolObservation::PlayerPosition {
                position,
                flags,
                client_time,
                ..
            } => {
                let owner = self.state.ownership.snapshot();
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
                    });
                }
            }
            _ => {}
        }
    }

    async fn enable_bot_control(&mut self, explicit: bool) -> bool {
        if !self.state.worker_running
            || (!explicit && self.state.player.operator_manual_off)
            || self.manual_airborne_blocks(Instant::now())
        {
            return false;
        }
        let _movement_guard = self.lock_movement_gate().await;
        if explicit {
            self.state.player.bot_on();
        }
        let ticket = self.state.ownership.begin(ControlMode::Bot);
        self.publish_ownership().await;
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
    /// supervisor pause-clear delivery succeeds. The caller holds the movement
    /// gate until the resulting ownership is published.
    async fn finish_bot_handoff(
        &mut self,
        ticket: crate::ownership::TransitionTicket,
        now: Instant,
    ) -> Result<bool, String> {
        // Never release player control for a superseded, duplicate, or wrong-target ticket.
        if ticket.target != ControlMode::Bot || !self.state.ownership.is_current(ticket) {
            return Ok(false);
        }
        let result = if self.state.upstream_connected {
            self.update_player_pause(false).await
        } else {
            Err("upstream unavailable".into())
        };
        match result {
            Ok(()) => {
                let committed = self.state.ownership.commit(ticket);
                if committed {
                    self.state.player.resumed();
                }
                Ok(committed)
            }
            Err(error) => {
                if self.state.ownership.fail(ticket) {
                    self.state.player.resume_failed(now);
                }
                Err(error)
            }
        }
    }

    async fn attach_player(&mut self, connection: u64) -> bool {
        let _movement_guard = self.lock_movement_gate().await;
        self.state.player.attach(connection);
        if !self.state.player.is_current(connection) {
            self.state.player.detach(connection);
            return false;
        }
        let paused = self.update_player_pause(true).await.is_ok();
        let mut movement_stopped = false;
        if paused {
            self.state.player.enter_attended_manual();
            self.state.ownership.player_attached_manual_off();
            self.publish_ownership().await;
            movement_stopped = self.send_movement_stop();
        } else {
            self.state.player.detach(connection);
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
        paused && movement_stopped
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
        self.try_enqueue_dispatch(GameplayDispatch::Unfenced(GameplayCommand::StopMovement))
            .is_ok()
    }

    async fn handle_worker(&mut self, msg: WorkerToProxy) -> bool {
        match msg {
            WorkerToProxy::Action(action) => {
                let id = action.id();
                let owner = self.state.ownership.snapshot();
                let allowed = if self.state.world_transfer_held {
                    Err("waiting for authoritative server transfer".into())
                } else {
                    self.state.worker.map_or_else(
                        || Err("worker is disabled".to_owned()),
                        |worker| {
                            authorize(&action, worker, owner).map_err(|error| format!("{error:?}"))
                        },
                    )
                };
                let result = match allowed {
                    Ok(()) => {
                        let movement_epoch = action.stamp().movement;
                        let sequence = self.next_movement_sequence();
                        let dispatch = GameplayDispatch::BotAction {
                            owned_stop_scope: action.owned_stop_scope(),
                            command: action.into_command(),
                            action_id: Some(id),
                            generation: owner.generation,
                            movement_epoch,
                            sequence,
                            world_generation: self.world_generation,
                        };
                        match self.try_enqueue_dispatch(dispatch) {
                            Ok(()) => ActionTransportResult::Accepted,
                            Err(reason) => ActionTransportResult::Rejected {
                                reason: reason.into(),
                            },
                        }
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
                self.send_worker(ProxyToWorker::ActionResult { action: id, result })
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
                    self.try_enqueue_dispatch(GameplayDispatch::BotAction {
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
                    self.try_enqueue_dispatch(GameplayDispatch::BotAction {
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
        if self.state.world_transfer_held {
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
        self.ownership_state.send_replace(owner);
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
            state,
            rx,
            worker_tx: Some(worker_tx),
            upstream_tx,
            supervisor_tx,
            diagnostics: test_diagnostics(),
            assistance_armed,
            ownership_state,
            movement_gate: Default::default(),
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
            .handle(SessionMessage::MovementPrediction {
                fall_land: false,
                world: 6,
                prediction: prediction.clone(),
            })
            .await;
        actor
            .handle(SessionMessage::MovementPrediction {
                fall_land: false,
                world: 7,
                prediction: LocalMovementPrediction {
                    epoch: owner.movement_epoch.next(),
                    ..prediction.clone()
                },
            })
            .await;
        actor
            .handle(SessionMessage::MovementPrediction {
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
            .handle(SessionMessage::MovementPrediction {
                fall_land: false,
                world: 7,
                prediction,
            })
            .await;
        actor.handle(SessionMessage::Observation(observation)).await;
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
            state,
            rx,
            worker_tx: Some(worker_tx),
            upstream_tx,
            supervisor_tx,
            diagnostics: test_diagnostics(),
            assistance_armed,
            ownership_state,
            movement_gate: Default::default(),
            world_generation: 1,
            movement_sequence: 0,
            last_worker_movement_sequence: None,
        };
        let (committed, mut result) = tokio::sync::oneshot::channel();
        actor
            .handle(SessionMessage::ForgetReconnectMemory { committed })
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
            world_generation: 1,
            movement_sequence: 0,
            last_worker_movement_sequence: None,
        };
        actor
            .handle(SessionMessage::PlayerAttached { connection: 1 })
            .await;
        assert!(matches!(
            upstream_rx.recv().await,
            Some(GameplayDispatch::Unfenced(GameplayCommand::StopMovement))
        ));
        actor
            .handle(SessionMessage::PlayerAttached { connection: 2 })
            .await;
        assert!(matches!(
            upstream_rx.recv().await,
            Some(GameplayDispatch::Unfenced(GameplayCommand::StopMovement))
        ));
        actor.handle(SessionMessage::UpstreamConnected(true)).await;
        actor.handle(SessionMessage::WorldAuthoritative(true)).await;

        actor
            .handle(SessionMessage::Attended {
                connection: 1,
                event: Box::new(SessionMessage::WorldAuthoritative(false)),
            })
            .await;
        assert!(
            actor.state.world_authoritative,
            "older bridge must not clear newer authority"
        );

        actor
            .handle(SessionMessage::PlayerDetached { connection: 1 })
            .await;
        assert_eq!(actor.state.player.count(), 1);
        assert!(actor.state.upstream_connected);
        assert!(actor.state.world_authoritative);

        let (bot_on_tx, bot_on_rx) = tokio::sync::oneshot::channel();
        actor
            .handle(SessionMessage::BotOn {
                committed: Some(bot_on_tx),
            })
            .await;
        assert_eq!(bot_on_rx.await, Ok(true));
        assert!(actor.state.ownership.snapshot().bot_allowed());
        let (bot_off_tx, bot_off_rx) = tokio::sync::oneshot::channel();
        actor
            .handle(SessionMessage::BotOff {
                committed: Some(bot_off_tx),
            })
            .await;
        assert_eq!(bot_off_rx.await, Ok(true));
        assert!(matches!(
            upstream_rx.recv().await,
            Some(GameplayDispatch::Unfenced(GameplayCommand::StopMovement))
        ));
        assert!(!actor.state.ownership.snapshot().bot_allowed());

        actor
            .handle(SessionMessage::PlayerDetached { connection: 2 })
            .await;
        assert_eq!(actor.state.player.count(), 0);
        assert!(!actor.state.upstream_connected);
        assert!(!actor.state.world_authoritative);

        // A delayed duplicate detach cannot tear down the next session.
        actor.handle(SessionMessage::UpstreamConnected(true)).await;
        actor.handle(SessionMessage::WorldAuthoritative(true)).await;
        actor
            .handle(SessionMessage::PlayerDetached { connection: 2 })
            .await;
        assert!(actor.state.world_authoritative);
        let (committed, enabled) = tokio::sync::oneshot::channel();
        actor
            .handle(SessionMessage::HeadlessReady {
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
            .handle(SessionMessage::BotOn {
                committed: Some(committed),
            })
            .await;
        assert_eq!(enabled.await, Ok(true));
        assert!(!actor.state.player.operator_manual_off);
        assert!(actor.state.ownership.snapshot().bot_allowed());
    }

    #[tokio::test]
    async fn player_login_starts_manual_off_and_queues_a_movement_stop() {
        let (_, rx) = mpsc::channel(8);
        let (worker_tx, mut worker_rx) = mpsc::channel(8);
        let (upstream_tx, mut upstream_rx) = mpsc::channel(8);
        let (supervisor_tx, mut supervisor_rx) = mpsc::channel(8);
        let mut state =
            ConfiguredSessionState::new(AccountId(1), LaneId(1), Some(WorkerGeneration::ZERO));
        state.upstream_connected = true;
        state.ownership = crate::ownership::AccountOwnership::new(ControlMode::Bot);
        let mut actor = ConfiguredSessionActor {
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
            world_generation: 1,
            movement_sequence: 0,
            last_worker_movement_sequence: None,
        };
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();

        actor
            .handle(SessionMessage::PreparePlayerLogin {
                connection: 10,
                ready: ready_tx,
            })
            .await;

        assert_eq!(ready_rx.await, Ok(true));
        assert!(matches!(
            supervisor_rx.recv().await,
            Some(SupervisorCommand::UpdatePause { set, .. }) if set.contains(PauseReasons::PLAYER_CONTROL)
        ));
        assert!(matches!(
            upstream_rx.recv().await,
            Some(GameplayDispatch::Unfenced(GameplayCommand::StopMovement))
        ));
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
            state,
            rx,
            worker_tx: Some(worker_tx),
            upstream_tx,
            supervisor_tx,
            diagnostics: test_diagnostics(),
            assistance_armed: tokio::sync::watch::channel(true).0,
            ownership_state: tokio::sync::watch::channel(owner).0,
            movement_gate: Default::default(),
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
            .handle(SessionMessage::Observation(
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
                .handle(SessionMessage::MovementPrediction {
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
        actor.handle(SessionMessage::Tick(idle)).await;
        assert!(
            !actor.state.ownership.snapshot().bot_allowed(),
            "accepted falling player motion must preserve manual owner beyond idle window"
        );
        assert!(supervisor_rx.try_recv().is_err());
        // A stale authoritative pose cannot clear the unresolved fall.
        actor
            .handle(SessionMessage::Observation(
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
            .handle(SessionMessage::Tick(
                idle + std::time::Duration::from_secs(1),
            ))
            .await;
        assert!(!actor.state.ownership.snapshot().bot_allowed());
        // Only newer same-mover/world landing evidence permits idle reclaim.
        actor
            .handle(SessionMessage::Observation(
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
            .handle(SessionMessage::Tick(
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
                .handle(SessionMessage::MovementPrediction {
                    world,
                    fall_land,
                    prediction: prediction(mover, time, flags),
                })
                .await;
            while worker_rx.try_recv().is_ok() {}
            assert!(actor.manual_airborne_blocks(at + std::time::Duration::from_secs(11)));
        }
        actor
            .handle(SessionMessage::MovementPrediction {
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
            .handle(SessionMessage::Tick(
                Instant::now() + actor.state.player.idle_window + std::time::Duration::from_secs(1),
            ))
            .await;
        assert!(actor.state.ownership.snapshot().bot_allowed());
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
            .handle(SessionMessage::PlayerMovement {
                at,
                airborne: Some(sample),
                committed,
            })
            .await;
        receiver.await.unwrap();
        assert!(actor.manual_airborne_blocks(at + std::time::Duration::from_secs(3)));
        actor
            .handle(SessionMessage::PlayerAirborneWriteAbandoned(
                ManualAirborneSample {
                    client_time: 42,
                    ..sample
                },
            ))
            .await;
        assert!(actor.manual_airborne_blocks(at + std::time::Duration::from_secs(3)));
        actor
            .handle(SessionMessage::PlayerAirborneWriteAbandoned(sample))
            .await;
        assert!(
            !actor.manual_airborne_blocks(at + std::time::Duration::from_secs(3)),
            "unwritten intent is not durable falling evidence"
        );
        while worker_rx.try_recv().is_ok() {}
        actor
            .handle(SessionMessage::Observation(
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
            .handle(SessionMessage::BotOff { committed: None })
            .await;
        actor
            .handle(SessionMessage::Observation(
                ProtocolObservation::PlayerPosition {
                    position,
                    moving: false,
                    flags: 0,
                    client_time: 44,
                },
            ))
            .await;
        actor
            .handle(SessionMessage::Tick(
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
                .handle(SessionMessage::Tick(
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
            .handle(SessionMessage::PlayerMovementContinued {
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
            .handle(SessionMessage::PlayerMovementContinued {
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
            .handle(SessionMessage::Tick(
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
            .handle(SessionMessage::PlayerCast {
                at: cast_at,
                committed,
            })
            .await;
        result.await.expect("player cast priority must commit");
        actor
            .handle(SessionMessage::Tick(
                activity_at + actor.state.player.idle_window,
            ))
            .await;
        assert!(
            supervisor_rx.try_recv().is_err(),
            "cast must restart the same idle delay"
        );
        actor
            .handle(SessionMessage::Tick(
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
    async fn failed_idle_resume_keeps_resume_armed_and_does_not_publish_bot_ownership() {
        let (_, rx) = mpsc::channel(8);
        let (worker_tx, mut worker_rx) = mpsc::channel(8);
        let (upstream_tx, _upstream_rx) = mpsc::channel(8);
        let (supervisor_tx, supervisor_rx) = mpsc::channel(8);
        drop(supervisor_rx);
        let mut actor = ConfiguredSessionActor {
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
        actor.handle(SessionMessage::Tick(idle_deadline)).await;

        assert!(actor.state.player.idle_resume_armed);
        assert!(!actor.state.ownership.snapshot().bot_allowed());
        assert!(matches!(
            worker_rx.recv().await,
            Some(ProxyToWorker::OwnershipChanged(owner)) if !owner.bot_allowed
        ));
        actor
            .handle(SessionMessage::Tick(
                idle_deadline + Duration::from_millis(250),
            ))
            .await;
        assert!(worker_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn queued_bot_movement_is_rejected_after_takeover_or_world_transition() {
        let (_, rx) = mpsc::channel(8);
        let (worker_tx, _worker_rx) = mpsc::channel(8);
        let (upstream_tx, mut upstream_rx) = mpsc::channel(8);
        let (supervisor_tx, _supervisor_rx) = mpsc::channel(8);
        let mut actor = ConfiguredSessionActor {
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
            world_generation: 1,
            movement_sequence: 0,
            last_worker_movement_sequence: None,
        };
        actor.state.ownership.player_attached_bot_on();
        let first_epoch = actor.state.ownership.snapshot().movement_epoch;
        actor
            .handle(SessionMessage::Worker(WorkerToProxy::Movement {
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
            .handle(SessionMessage::Worker(WorkerToProxy::Movement {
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
            .handle(SessionMessage::Worker(WorkerToProxy::Movement {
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
            .handle(SessionMessage::WorldTransition {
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
        actor.handle(action(1, before)).await;
        let queued = upstream_rx.try_recv().expect("an ordinary cast was queued");
        let _ = worker_rx.try_recv();

        let (committed, receiver) = tokio::sync::oneshot::channel();
        actor
            .handle(SessionMessage::WorldTransition {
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
        actor.handle(action(2, after)).await;
        assert!(matches!(
            worker_rx.try_recv(),
            Ok(ProxyToWorker::ActionResult {
                result: ActionTransportResult::Rejected { .. },
                ..
            })
        ));
        actor
            .handle(SessionMessage::Worker(WorkerToProxy::Movement {
                movement: MovementId(1),
                epoch: after.movement_epoch,
                destination: Vec3::new(1.0, 2.0, 3.0),
            }))
            .await;
        assert!(upstream_rx.try_recv().is_err());
        actor
            .handle(SessionMessage::WorldTransferReady {
                world: generation.wrapping_sub(1),
            })
            .await;
        assert!(actor.state.world_transfer_held);
        assert!(worker_rx.try_recv().is_err());
        actor
            .handle(SessionMessage::WorldTransferReady { world: generation })
            .await;
        assert!(matches!(
            worker_rx.try_recv(),
            Ok(ProxyToWorker::OwnershipChanged(owner)) if owner.bot_allowed && !owner.world_transfer_held
        ));
        actor.handle(action(3, before)).await;
        assert!(
            upstream_rx.try_recv().is_err(),
            "old worker action after arrival"
        );
        actor.handle(action(4, after)).await;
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
            state,
            rx,
            worker_tx: Some(worker_tx),
            upstream_tx,
            supervisor_tx,
            diagnostics: test_diagnostics(),
            assistance_armed,
            ownership_state,
            movement_gate: Default::default(),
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
            actor.handle(input).await;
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
            .handle(SessionMessage::PlayerMovementContinued {
                at: held_at,
                generation,
            })
            .await;
        actor
            .handle(SessionMessage::Tick(at + Duration::from_secs(2)))
            .await;
        assert!(!actor.state.ownership.snapshot().bot_allowed());
        assert!(supervisor_rx.try_recv().is_err());
        actor
            .handle(SessionMessage::Tick(held_at + Duration::from_secs(2)))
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
            state.player.bot_on();
            state.ownership.player_attached_bot_on();
            let owner = state.ownership.snapshot();
            let (ownership_state, ownership_rx) = tokio::sync::watch::channel(owner);
            let actor = ConfiguredSessionActor {
                state,
                rx,
                worker_tx: Some(worker_tx),
                upstream_tx,
                supervisor_tx,
                diagnostics: test_diagnostics(),
                assistance_armed: tokio::sync::watch::channel(true).0,
                ownership_state,
                movement_gate: Default::default(),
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
                assert!(
                    !tokio::time::timeout(Duration::from_secs(1), ack)
                        .await
                        .expect("explicit pause must not wait for queue capacity")
                        .unwrap(),
                    "stop could not be queued, so do not claim it was"
                );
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
            actor.handle(input).await;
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
                state,
                rx,
                worker_tx: None,
                upstream_tx,
                supervisor_tx,
                diagnostics: test_diagnostics(),
                assistance_armed: tokio::sync::watch::channel(false).0,
                ownership_state: tokio::sync::watch::channel(current).0,
                movement_gate: Default::default(),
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
            state,
            rx,
            worker_tx: Some(worker_tx),
            upstream_tx,
            supervisor_tx,
            diagnostics: test_diagnostics(),
            assistance_armed: tokio::sync::watch::channel(false).0,
            ownership_state,
            movement_gate: Default::default(),
            world_generation: 1,
            movement_sequence: 0,
            last_worker_movement_sequence: None,
        };
        let prior = *ownership_rx.borrow();
        let (committed, reply) = tokio::sync::oneshot::channel();
        actor
            .handle(SessionMessage::BotOn {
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
            state: ConfiguredSessionState::new(AccountId(1), LaneId(1), None),
            rx,
            worker_tx: None,
            upstream_tx,
            supervisor_tx,
            diagnostics: test_diagnostics(),
            assistance_armed: tokio::sync::watch::channel(false).0,
            ownership_state: tokio::sync::watch::channel(initial_owner).0,
            movement_gate: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            world_generation: 1,
            movement_sequence: 0,
            last_worker_movement_sequence: None,
        };
        actor
            .handle(SessionMessage::BotOn {
                committed: Some(committed),
            })
            .await;
        assert!(!result.await.unwrap());
        assert_eq!(actor.state.ownership.snapshot(), initial_owner);
    }
}
