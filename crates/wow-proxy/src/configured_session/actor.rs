use super::state::ConfiguredSessionState;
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
    WorldTransferReady,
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
        prediction: LocalMovementPrediction,
    },
    ForgetReconnectMemory {
        committed: tokio::sync::oneshot::Sender<bool>,
    },
    Shutdown,
}

#[derive(Clone, Debug)]
pub enum GameplayDispatch {
    Unfenced(GameplayCommand),
    BotAction {
        command: GameplayCommand,
        action_id: Option<ActionId>,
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
            SessionMessage::PlayerMovement { at, committed } => {
                let movement_guard = self.lock_movement_gate().await;
                let changed = self.state.take_manual_movement(at);
                // Publish the fence locally before releasing the validated
                // player input. Worker and supervisor queues must not hold
                // the human's movement acknowledgement hostage.
                let notification = changed.then(|| self.publish_local_ownership());
                let _ = committed.send(());
                drop(movement_guard);
                if let Some(owner) = notification {
                    self.diagnostics.record(
                        DiagnosticStream::ProxyMovement,
                        self.state.lane,
                        "player_movement_takeover",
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
            input @ (SessionMessage::PlayerCast { .. }
            | SessionMessage::PlayerTalentInput { .. }) => {
                let (at, committed, event) = match input {
                    SessionMessage::PlayerCast { at, committed } => {
                        (at, committed, "player_cast_takeover")
                    }
                    SessionMessage::PlayerTalentInput { at, committed } => {
                        (at, committed, "player_talent_takeover")
                    }
                    _ => unreachable!(),
                };
                let movement_guard = self.lock_movement_gate().await;
                if event == "player_talent_takeover" {
                    self.send_worker(ProxyToWorker::observation(
                        ProtocolObservation::PlayerTalentInput,
                    ))
                    .await;
                }
                self.state.player.moved(at);
                // A player login places the session in explicit manual-off
                // mode. Movement from that client must not turn the bot back
                // into a requested owner or arm an idle resume.
                if self.state.player.explicit_manual_off {
                    let _ = committed.send(());
                    return false;
                }
                // Cast and talent input temporarily take control and refresh
                // an existing idle window. Movement publishes its fence before notifying the worker.
                if !self.state.ownership.snapshot().bot_allowed() {
                    let _ = committed.send(());
                    return false;
                }
                self.state.ownership.player_movement_takeover();
                let owner = self.state.ownership.snapshot();
                tracing::info!(lane=?self.state.lane, generation=?owner.generation, movement_epoch=?owner.movement_epoch, idle_resume_ms=self.state.player.idle_window.as_millis(), source=event, "player input took control; bot resume armed");
                self.publish_ownership().await;
                let _ = committed.send(());
                drop(movement_guard);
                self.diagnostics.record(
                    DiagnosticStream::ProxyMovement,
                    self.state.lane,
                    event,
                    serde_json::json!({
                        "generation": owner.generation.get(),
                        "movement_epoch": owner.movement_epoch.get(),
                        "idle_resume_ms": self.state.player.idle_window.as_millis() as u64,
                    }),
                );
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
                let movement_stopped = committed && self.send_movement_stop().await;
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
                if self.state.player.should_resume(now) && self.state.upstream_connected {
                    let _movement_guard = self.lock_movement_gate().await;
                    let ticket = self.state.ownership.begin(ControlMode::Bot);
                    match self.update_player_pause(false).await {
                        Ok(()) if self.state.ownership.commit(ticket) => {
                            self.state.player.resumed();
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
                        Ok(()) => {
                            tracing::warn!(lane=?self.state.lane, "player idle window elapsed; bot resume transition became stale");
                        }
                        Err(error) => {
                            self.state.ownership.fail(ticket);
                            self.state.player.resume_failed(now);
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
            SessionMessage::WorldTransferReady => {
                if self.state.world_transfer_held {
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
                let _movement_guard = self.lock_movement_gate().await;
                self.state.ownership.fence_movement();
                self.world_generation = self.world_generation.wrapping_add(1).max(1);
                let epoch = self.state.ownership.snapshot().movement_epoch;
                self.publish_ownership().await;
                let _ = committed.send((epoch, self.world_generation));
                false
            }
            SessionMessage::MovementPrediction { world, prediction } => {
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
                    self.send_worker(ProxyToWorker::observation(
                        ProtocolObservation::MovementPrediction(Box::new(prediction)),
                    ))
                    .await;
                }
                false
            }
            SessionMessage::Observation(observation) => {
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
                    let _ = committed.send(false);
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
                    let _ = committed.send(false);
                }
                false
            }
            SessionMessage::Shutdown => true,
        }
    }

    async fn enable_bot_control(&mut self, explicit: bool) -> bool {
        if !self.state.worker_running || (!explicit && self.state.player.operator_manual_off) {
            return false;
        }
        let _movement_guard = self.lock_movement_gate().await;
        if explicit {
            self.state.player.bot_on();
        }
        let ticket = self.state.ownership.begin(ControlMode::Bot);
        self.publish_ownership().await;
        let committed = self.state.upstream_connected && self.state.ownership.commit(ticket);
        if committed {
            let _ = self.update_player_pause(false).await;
        }
        let owner = self.state.ownership.snapshot();
        tracing::info!(lane=?self.state.lane, committed, explicit, generation=?owner.generation, movement_epoch=?owner.movement_epoch, "bot ownership enable requested");
        self.publish_ownership().await;
        committed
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
            movement_stopped = self.send_movement_stop().await;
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

    async fn send_movement_stop(&self) -> bool {
        self.upstream_tx
            .send(GameplayDispatch::Unfenced(GameplayCommand::StopMovement))
            .await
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
                            command: action.into_command(),
                            action_id: Some(id),
                            generation: owner.generation,
                            movement_epoch,
                            sequence,
                            world_generation: self.world_generation,
                        };
                        match self.upstream_tx.send(dispatch).await {
                            Ok(()) => ActionTransportResult::Accepted,
                            Err(_) => ActionTransportResult::Rejected {
                                reason: "upstream closed".into(),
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
            WorkerToProxy::ReconnectMemoryForgotten(request) => {
                if self
                    .state
                    .pending_forget
                    .as_ref()
                    .is_some_and(|(pending, _)| *pending == request)
                    && let Some((_, committed)) = self.state.pending_forget.take()
                {
                    let _ = committed.send(true);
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
                if accepted {
                    if let Some(worker) = self.state.worker {
                        self.last_worker_movement_sequence = Some((worker, movement.get()));
                    }
                    let sequence = self.next_movement_sequence();
                    let _ = self
                        .upstream_tx
                        .send(GameplayDispatch::BotAction {
                            command: GameplayCommand::MoveTo(destination),
                            action_id: None,
                            generation: owner.generation,
                            movement_epoch: owner.movement_epoch,
                            sequence,
                            world_generation: self.world_generation,
                        })
                        .await;
                }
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
                if accepted {
                    if let Some(worker) = self.state.worker {
                        self.last_worker_movement_sequence = Some((worker, movement.get()));
                    }
                    let sequence = self.next_movement_sequence();
                    let _ = self
                        .upstream_tx
                        .send(GameplayDispatch::BotAction {
                            command: GameplayCommand::StopMovement,
                            action_id: None,
                            generation: owner.generation,
                            movement_epoch: owner.movement_epoch,
                            sequence,
                            world_generation: self.world_generation,
                        })
                        .await;
                }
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
        let bot_allowed = owner.bot_allowed() && !self.state.world_transfer_held;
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
                world: 6,
                prediction: prediction.clone(),
            })
            .await;
        actor
            .handle(SessionMessage::MovementPrediction {
                world: 7,
                prediction: LocalMovementPrediction {
                    epoch: owner.movement_epoch.next(),
                    ..prediction.clone()
                },
            })
            .await;
        actor
            .handle(SessionMessage::MovementPrediction {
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
            ))
            .await;
        assert!(matches!(
            result.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert!(upstream_rx.try_recv().is_err());
        actor
            .handle_worker(WorkerToProxy::ReconnectMemoryForgotten(request))
            .await;
        assert!(result.await.unwrap());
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
        actor.handle(SessionMessage::WorldTransferReady).await;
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
    async fn manual_movement_fence_precedes_busy_worker_notification() {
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
            actor
                .handle(SessionMessage::PlayerMovement { at, committed })
                .await;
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
                HandoffInput::Movement => SessionMessage::PlayerMovement { at, committed },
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
