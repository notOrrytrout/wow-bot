//! Per-lane advisory death-risk persistence. All database work is owned by the
//! bounded actor; this lane only submits and polls typed evidence.
use super::LaneEngine;
use std::{collections::BTreeMap, time::Instant};
use wow_control_proto::{MemoryForgetOutcome, WorkerToProxy};
use wow_domain::{RequestId, StateRevision, WorkerGeneration};
use wow_infra::memory::durable::{
    DeathRiskRecord, MemoryBackendStatus, MemoryBinding, MemoryClient, MemoryForget, MemoryResult,
    MemoryWork, WriteDeathRisks,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct World {
    character: u64,
    entry: StateRevision,
    worker: WorkerGeneration,
}
impl World {
    fn current(engine: &LaneEngine) -> Option<Self> {
        let state = &engine.state.authoritative.session;
        Some(Self {
            character: state
                .character_guid
                .filter(|guid| state.in_world && !state.awaiting_world_entry && *guid != 0)?,
            entry: state.world_entry_revision?,
            worker: engine.state.worker,
        })
    }
}
#[derive(Default)]
pub(super) struct LaneMemory {
    client: Option<MemoryClient>,
    required: bool,
    world: Option<World>,
    token: u64,
    generation: Option<u64>,
    previous_generation: Option<(u64, u64)>,
    forget_barriers: BTreeMap<u64, Option<u64>>,
    pending_load: Option<()>,
    pending_write: Option<()>,
    load_blocked: bool,
    backend_ready: bool,
    pending_forget: Option<(MemoryForget, Option<World>)>,
    status: &'static str,
    committed_writes: u64,
    failed_writes: u64,
}
impl LaneMemory {
    pub(super) fn new(client: Option<MemoryClient>, required: bool) -> Self {
        let status = if client.is_some() {
            "backend_pending"
        } else {
            "backend_unavailable"
        };
        Self {
            client,
            required,
            status,
            ..Default::default()
        }
    }
    fn binding(&self) -> Option<MemoryBinding> {
        Some(MemoryBinding {
            token: self.token,
            character: self.world?.character,
        })
    }
    fn invalidate(&mut self) {
        self.token = self.token.wrapping_add(1).max(1);
        self.generation = None;
        self.pending_load = None;
        if self.pending_write.take().is_some() {
            self.failed_writes = self.failed_writes.saturating_add(1);
        }
        self.load_blocked = false;
    }
    pub(super) fn reset_world(&mut self) {
        self.invalidate();
        self.world = None;
    }
    fn sync_world(&mut self, world: Option<World>) {
        if self.world != world {
            if world.is_some_and(|world| {
                self.previous_generation
                    .is_some_and(|(character, _)| character != world.character)
            }) {
                self.previous_generation = None;
            }
            self.invalidate();
            self.world = world;
            if self.backend_ready {
                self.status = "backend_ready_awaiting_character";
            }
        }
    }
    fn degrade(&mut self, status: &'static str) {
        self.status = status;
        self.generation = None;
        self.pending_load = None;
        // An admitted request that failed explicitly cannot be replayed merely
        // because a scheduler tick occurred. A new world or backend readiness
        // transition may establish a different opportunity.
        self.load_blocked = true;
    }

    pub(super) fn gameplay_ready(&self) -> bool {
        !self.required
            || self.client.as_ref().is_some_and(|client| {
                matches!(client.backend_status(), MemoryBackendStatus::Ready) && !client.is_closed()
            })
    }
    pub(super) fn diagnostics(&self) -> serde_json::Value {
        serde_json::json!({"required":self.required,"status":if self.status.is_empty(){"unconfigured"}else{self.status},"scope":"configured_server_account_confirmed_character","committed_writes":self.committed_writes,"unconfirmed_writes":self.failed_writes,"loaded":self.generation.is_some()})
    }
    pub(super) fn record(&mut self, records: Vec<DeathRiskRecord>, _now: Instant) {
        if records.is_empty() || self.client.is_none() {
            return;
        }
        if let Some((binding, generation)) = self.binding().zip(self.generation)
            && self.backend_ready
            && self.pending_forget.is_none()
            && self.pending_write.is_none()
            && self.client.as_ref().is_some_and(|client| {
                client.try_work(MemoryWork::Store {
                    binding,
                    generation,
                    records,
                })
            })
        {
            self.pending_write = Some(());
            return;
        }
        self.failed_writes = self.failed_writes.saturating_add(1);
        tracing::warn!(
            "death-risk evidence retained locally; durable write not admitted (scope not loaded, forget pending, or queue full)"
        );
        // Scope/load state is not fabricated. Never retag this discarded event
        // with a later generation after a forget or scope change.
        if self.generation.is_some()
            && self.pending_forget.is_none()
            && self.pending_write.is_none()
        {
            self.degrade("write_queue_unavailable");
        }
    }
    pub(super) async fn finish(&mut self) {
        if let Some(client) = self.client.take() {
            client.finish().await;
        }
    }
}
impl LaneEngine {
    pub(super) fn service_durable_memory(&mut self) {
        let world = World::current(self);
        let now = Instant::now();
        self.durable_memory.sync_world(world);
        for _ in 0..16 {
            let Some(result) = self
                .durable_memory
                .client
                .as_mut()
                .and_then(MemoryClient::try_result)
            else {
                break;
            };
            match result {
                MemoryResult::Loaded { binding, result }
                    if self.durable_memory.binding() == Some(binding)
                        && self.durable_memory.pending_load.take().is_some()
                        && self.durable_memory.pending_forget.is_none() =>
                {
                    match result {
                        Ok(loaded) => {
                            if let Some(expected) = self
                                .durable_memory
                                .forget_barriers
                                .get_mut(&binding.character)
                            {
                                if expected.is_none_or(|prior| loaded.generation <= prior) {
                                    // An unconfirmed clear cannot resurrect the old
                                    // local advisory risks. A database rollback is not
                                    // proof of a newer clear; never lower the witness.
                                    if expected.is_none() {
                                        *expected = Some(loaded.generation);
                                    }
                                    self.durable_memory.degrade("forget_unresolved");
                                    continue;
                                }
                                self.durable_memory
                                    .forget_barriers
                                    .remove(&binding.character);
                                self.safety.forget_death_risks();
                            }
                            if let Some((character, generation)) =
                                self.durable_memory.previous_generation
                                && character == binding.character
                            {
                                if loaded.generation < generation {
                                    self.durable_memory.degrade("generation_rollback");
                                    continue;
                                }
                                if loaded.generation > generation {
                                    self.safety.forget_death_risks();
                                }
                            }
                            self.durable_memory.previous_generation =
                                Some((binding.character, loaded.generation));
                            self.durable_memory.generation = Some(loaded.generation);
                            self.durable_memory.status = "loaded";
                            self.durable_memory.load_blocked = false;
                            self.safety
                                .restore_death_risks(binding.character, loaded.records, now);
                        }
                        Err(reason) => {
                            tracing::warn!(%reason,"durable death-risk load not confirmed");
                            self.durable_memory.degrade("load_failed");
                        }
                    }
                }
                MemoryResult::Stored { binding, result }
                    if self.durable_memory.binding() == Some(binding)
                        && self.durable_memory.pending_write.take().is_some()
                        && self.durable_memory.pending_forget.is_none() =>
                {
                    match result {
                        Ok(WriteDeathRisks::Committed) => {
                            self.durable_memory.committed_writes =
                                self.durable_memory.committed_writes.saturating_add(1);
                            if self.durable_memory.generation.is_some() {
                                self.durable_memory.status = "loaded";
                            }
                        }
                        Ok(WriteDeathRisks::StaleGeneration) => {
                            self.durable_memory.failed_writes =
                                self.durable_memory.failed_writes.saturating_add(1);
                            self.safety.forget_death_risks();
                            self.durable_memory.invalidate();
                            self.durable_memory.degrade("generation_changed");
                        }
                        Err(reason) => {
                            tracing::warn!(%reason,"durable death-risk write not confirmed");
                            self.durable_memory.failed_writes =
                                self.durable_memory.failed_writes.saturating_add(1);
                            self.durable_memory.invalidate();
                            self.durable_memory.degrade("write_failed");
                        }
                    }
                }
                MemoryResult::Forgotten { request, result }
                    if self.durable_memory.pending_forget.as_ref().is_some_and(
                        |(expected, _)| {
                            expected.request == request.request
                                && expected.character == request.character
                        },
                    ) =>
                {
                    let (_, expected_world) = self
                        .durable_memory
                        .pending_forget
                        .take()
                        .expect("matching forget");
                    let outcome = match result {
                        Ok(generation) => {
                            let higher = self
                                .durable_memory
                                .forget_barriers
                                .get(&request.character)
                                .is_none_or(|expected| {
                                    expected.is_none_or(|prior| generation > prior)
                                });
                            // A transaction really cleared this scoped DB, but a
                            // non-advancing generation cannot reauthorize writes.
                            if higher {
                                self.durable_memory
                                    .forget_barriers
                                    .remove(&request.character);
                            }
                            if world == expected_world {
                                if higher {
                                    self.durable_memory.generation = Some(generation);
                                    self.durable_memory.previous_generation =
                                        Some((request.character, generation));
                                    self.durable_memory.status = "loaded";
                                } else {
                                    self.durable_memory.degrade("generation_rollback");
                                }
                            }
                            MemoryForgetOutcome::DurableCleared
                        }
                        Err(reason) => {
                            tracing::warn!(%reason,"durable memory clear not confirmed");
                            self.durable_memory.degrade("forget_failed");
                            MemoryForgetOutcome::LocalOnlyFailed
                        }
                    };
                    self.publish_memory_forget(RequestId(request.request), outcome);
                }
                _ => {} // Other world/session/token results have no authority.
            }
        }
        let backend = self.durable_memory.client.as_ref().map(|client| {
            if client.is_closed() {
                MemoryBackendStatus::Unavailable("memory actor closed".into())
            } else {
                client.backend_status()
            }
        });
        match backend {
            Some(MemoryBackendStatus::Ready) => {
                if !self.durable_memory.backend_ready {
                    self.durable_memory.backend_ready = true;
                    self.durable_memory.load_blocked = false;
                    self.durable_memory.status = "backend_ready_awaiting_character";
                }
            }
            Some(MemoryBackendStatus::Pending) => {
                self.durable_memory.backend_ready = false;
                self.durable_memory.status = "backend_pending";
                return;
            }
            Some(MemoryBackendStatus::Unavailable(_)) => {
                self.durable_memory.backend_ready = false;
                if let Some((request, _)) = self.durable_memory.pending_forget.take() {
                    self.publish_memory_forget(
                        RequestId(request.request),
                        MemoryForgetOutcome::LocalOnlyFailed,
                    );
                }
                if self.durable_memory.pending_load.is_some()
                    || self.durable_memory.pending_write.is_some()
                    || self.durable_memory.generation.is_some()
                {
                    self.durable_memory.invalidate();
                }
                self.durable_memory.status = "backend_unavailable";
                return;
            }
            None => return,
        }
        let memory = &mut self.durable_memory;
        if memory.pending_forget.is_none()
            && memory.pending_load.is_none()
            && memory.generation.is_none()
            && !memory.load_blocked
            && let Some(binding) = memory.binding()
        {
            // No command was admitted if the queue is full. Its observable
            // capacity, not elapsed time, determines when it may be submitted.
            if memory
                .client
                .as_ref()
                .is_none_or(|client| client.work_capacity() == 0)
            {
                memory.status = "load_queue_unavailable";
                return;
            }
            memory.token = memory.token.wrapping_add(1).max(1);
            let binding = MemoryBinding {
                token: memory.token,
                ..binding
            };
            if memory
                .client
                .as_ref()
                .is_some_and(|client| client.try_work(MemoryWork::Load(binding)))
            {
                memory.pending_load = Some(());
                memory.status = "loading";
            } else {
                memory.status = "load_queue_unavailable";
            }
        }
    }
    fn publish_memory_forget(&mut self, request: RequestId, outcome: MemoryForgetOutcome) {
        if self
            .proxy
            .try_send(WorkerToProxy::ReconnectMemoryForgotten(request, outcome))
            .is_err()
        {
            tracing::warn!("memory clear response delivery not confirmed");
        }
    }
    pub(super) fn forget_durable_memory(&mut self, request: RequestId) {
        let world = World::current(self);
        self.durable_memory.sync_world(world);
        // A rare protected operator clear may establish a bounded local
        // barrier until the corresponding durable generation changes.
        if let Some(world) = world
            && self.durable_memory.client.is_some()
        {
            if !self
                .durable_memory
                .forget_barriers
                .contains_key(&world.character)
                && self.durable_memory.forget_barriers.len() >= 32
            {
                self.publish_memory_forget(request, MemoryForgetOutcome::NotConfirmed);
                return;
            }
            let known = self.durable_memory.generation.or_else(|| {
                self.durable_memory
                    .previous_generation
                    .filter(|(character, _)| *character == world.character)
                    .map(|(_, generation)| generation)
            });
            self.durable_memory
                .forget_barriers
                .entry(world.character)
                .or_insert(known);
        }
        self.safety.forget_death_risks();
        self.durable_memory.invalidate();
        let Some(world) = world else {
            self.publish_memory_forget(request, MemoryForgetOutcome::LocalOnlyNoCharacter);
            return;
        };
        let Some(client) = self.durable_memory.client.as_ref() else {
            self.publish_memory_forget(request, MemoryForgetOutcome::LocalOnlyUnavailable);
            return;
        };
        let forget = MemoryForget {
            request: request.get(),
            character: world.character,
        };
        if self.durable_memory.pending_forget.is_none()
            && matches!(client.backend_status(), MemoryBackendStatus::Ready)
            && !client.is_closed()
            && client.forget_capacity() > 0
            && client.try_forget(forget)
        {
            self.durable_memory.pending_forget = Some((forget, Some(world)));
            self.durable_memory.status = "forget_pending";
        } else {
            self.durable_memory.degrade("forget_failed");
            self.publish_memory_forget(request, MemoryForgetOutcome::LocalOnlyFailed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use wow_domain::{EntityId, Mission, MissionId, WorldPosition};
    use wow_infra::memory::durable::{LoadedDeathRisks, MemoryActorChannels, wall_time_ms};
    use wow_state::{
        AuthoritativeState,
        entities::{EntityKind, EntityState},
        position::MovementProvenance,
    };

    fn fixture() -> (
        LaneEngine,
        MemoryActorChannels,
        tokio::sync::mpsc::Receiver<WorkerToProxy>,
    ) {
        let (client, channels) = MemoryClient::channel();
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.session.world_entry_revision = Some(StateRevision(1));
        state.position.player = Some(WorldPosition {
            map: 1,
            ..Default::default()
        });
        state.position.provenance = MovementProvenance::Server;
        state.entities.0.insert(
            EntityId(1),
            EntityState {
                id: EntityId(1),
                kind: EntityKind::Player,
                health: Some((10, 10)),
                position: state.position.player,
                ..Default::default()
            },
        );
        state.entities.0.insert(
            EntityId(2),
            EntityState {
                id: EntityId(2),
                entry: 42,
                kind: EntityKind::Unit,
                hostile: true,
                target: Some(EntityId(1)),
                health: Some((10, 10)),
                position: state.position.player,
                ..Default::default()
            },
        );
        let (engine, out) = super::super::tests::test_engine(Mission::quest(MissionId(1)), state);
        (
            engine.with_durable_memory(Some(client), true),
            channels,
            out,
        )
    }
    fn start_load(engine: &mut LaneEngine, channels: &mut MemoryActorChannels) -> MemoryBinding {
        engine.service_durable_memory();
        let MemoryWork::Load(binding) = channels.work.try_recv().unwrap() else {
            panic!("expected load")
        };
        binding
    }
    fn loaded(
        engine: &mut LaneEngine,
        channels: &mut MemoryActorChannels,
        binding: MemoryBinding,
        records: Vec<DeathRiskRecord>,
    ) {
        channels
            .result
            .try_send(MemoryResult::Loaded {
                binding,
                result: Ok(LoadedDeathRisks {
                    generation: 3,
                    records,
                }),
            })
            .unwrap();
        engine.service_durable_memory();
    }
    #[test]
    fn durable_memory_load_fences_character_world_and_retains_observed_risk() {
        let (mut engine, mut channels, _) = fixture();
        let original = start_load(&mut engine, &mut channels);
        let record = DeathRiskRecord::observed(
            42,
            engine.state.authoritative.position.player.unwrap(),
            wall_time_ms() - 299_000,
        )
        .unwrap();
        loaded(&mut engine, &mut channels, original, vec![record]);
        assert_eq!(
            engine
                .safety
                .reconnect_death_risk_count(&engine.state.authoritative, Instant::now()),
            1
        );
        assert_eq!(
            engine.safety.reconnect_death_risk_count(
                &engine.state.authoritative,
                Instant::now() + Duration::from_secs(3600)
            ),
            1
        );
        engine.state.authoritative.session.character_guid = Some(7);
        engine.state.authoritative.session.world_entry_revision = Some(StateRevision(2));
        let new = start_load(&mut engine, &mut channels);
        assert_ne!(original.token, new.token);
        assert_eq!(new.character, 7);
        channels
            .result
            .try_send(MemoryResult::Loaded {
                binding: original,
                result: Ok(LoadedDeathRisks {
                    generation: 99,
                    records: vec![record],
                }),
            })
            .unwrap();
        engine.service_durable_memory();
        assert!(engine.durable_memory.generation.is_none());
        loaded(&mut engine, &mut channels, new, vec![]);
        assert_eq!(engine.durable_memory.generation, Some(3));
        assert_eq!(
            engine
                .safety
                .reconnect_death_risk_count(&engine.state.authoritative, Instant::now()),
            0
        );
    }
    #[tokio::test]
    async fn durable_memory_only_confirmed_death_admits_write_and_waits_for_commit() {
        let (mut engine, mut channels, _) = fixture();
        let binding = start_load(&mut engine, &mut channels);
        loaded(&mut engine, &mut channels, binding, vec![]);
        // Prediction-only risk remains local, never persisted.
        engine.state.authoritative.position.provenance = MovementProvenance::BotPrediction;
        assert!(
            engine
                .safety
                .record_death(&engine.state.authoritative)
                .is_empty()
        );
        engine.state.authoritative.position.provenance = MovementProvenance::Server;
        engine.last_logged_player_life_status = Some(super::super::PlayerLifeStatus::Alive);
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .mark_dead();
        engine.tick_mission().await;
        let MemoryWork::Store {
            binding: written,
            generation,
            records,
        } = channels.work.try_recv().unwrap()
        else {
            panic!("expected actual confirmed death record")
        };
        assert_eq!(written, binding);
        assert_eq!(generation, 3);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].entry, 42);
        assert_eq!(engine.durable_memory.committed_writes, 0);
        channels
            .result
            .try_send(MemoryResult::Stored {
                binding,
                result: Ok(WriteDeathRisks::Committed),
            })
            .unwrap();
        engine.service_durable_memory();
        assert_eq!(engine.durable_memory.committed_writes, 1);
    }
    #[test]
    fn durable_memory_forget_waits_for_character_generation_and_rejects_stale_completion() {
        let (mut engine, mut channels, mut out) = fixture();
        let binding = start_load(&mut engine, &mut channels);
        loaded(&mut engine, &mut channels, binding, vec![]);
        engine.forget_durable_memory(RequestId(4));
        let request = channels.forget.try_recv().unwrap();
        assert_eq!(request.character, 1);
        assert!(out.try_recv().is_err());
        channels
            .result
            .try_send(MemoryResult::Loaded {
                binding,
                result: Ok(LoadedDeathRisks {
                    generation: 3,
                    records: vec![],
                }),
            })
            .unwrap();
        engine.service_durable_memory();
        assert!(engine.durable_memory.generation.is_none());
        channels
            .result
            .try_send(MemoryResult::Forgotten {
                request,
                result: Ok(4),
            })
            .unwrap();
        engine.service_durable_memory();
        assert_eq!(engine.durable_memory.generation, Some(4));
        assert!(matches!(
            out.try_recv(),
            Ok(WorkerToProxy::ReconnectMemoryForgotten(
                RequestId(4),
                MemoryForgetOutcome::DurableCleared
            ))
        ));
        engine.state.authoritative.session.in_world = false;
        engine.forget_durable_memory(RequestId(5));
        assert!(channels.forget.try_recv().is_err());
        assert!(matches!(
            out.try_recv(),
            Ok(WorkerToProxy::ReconnectMemoryForgotten(
                RequestId(5),
                MemoryForgetOutcome::LocalOnlyNoCharacter
            ))
        ));
    }
    #[test]
    fn durable_memory_silence_retains_admitted_load_and_queue_capacity_admits_new_scope() {
        let (mut engine, mut channels, _) = fixture();
        let binding = start_load(&mut engine, &mut channels);
        for _ in 0..10 {
            engine.service_durable_memory();
            assert!(channels.work.try_recv().is_err());
            assert_eq!(engine.durable_memory.status, "loading");
            assert!(engine.durable_memory.pending_load.is_some());
        }
        loaded(&mut engine, &mut channels, binding, vec![]);
        assert_eq!(engine.durable_memory.generation, Some(3));
        engine.state.authoritative.session.world_entry_revision = Some(StateRevision(2));
        let client = engine.durable_memory.client.as_ref().unwrap();
        for _ in 0..8 {
            assert!(client.try_work(MemoryWork::Load(binding)));
        }
        engine.service_durable_memory();
        assert_eq!(engine.durable_memory.status, "load_queue_unavailable");
        assert!(engine.durable_memory.pending_load.is_none());
        for _ in 0..8 {
            assert!(channels.work.try_recv().is_ok());
        }
        let new_binding = start_load(&mut engine, &mut channels);
        assert_ne!(binding, new_binding);
    }
    #[test]
    fn durable_memory_reconnect_only_confirmed_generation_change_clears_old_risks() {
        let (mut engine, mut channels, _) = fixture();
        let first = start_load(&mut engine, &mut channels);
        let record = DeathRiskRecord::observed(
            42,
            engine.state.authoritative.position.player.unwrap(),
            wall_time_ms(),
        )
        .unwrap();
        loaded(&mut engine, &mut channels, first, vec![record]);
        assert_eq!(
            engine
                .safety
                .reconnect_death_risk_count(&engine.state.authoritative, Instant::now()),
            1
        );
        engine.durable_memory.reset_world();
        engine.state.authoritative.session.world_entry_revision = Some(StateRevision(2));
        let second = start_load(&mut engine, &mut channels);
        loaded(&mut engine, &mut channels, second, vec![]);
        assert_eq!(
            engine
                .safety
                .reconnect_death_risk_count(&engine.state.authoritative, Instant::now()),
            1,
            "same generation retains existing confirmed local risk"
        );
        engine.durable_memory.reset_world();
        engine.state.authoritative.session.world_entry_revision = Some(StateRevision(3));
        let rollback = start_load(&mut engine, &mut channels);
        channels
            .result
            .try_send(MemoryResult::Loaded {
                binding: rollback,
                result: Ok(LoadedDeathRisks {
                    generation: 2,
                    records: vec![],
                }),
            })
            .unwrap();
        engine.service_durable_memory();
        assert_eq!(engine.durable_memory.status, "generation_rollback");
        assert_eq!(engine.durable_memory.previous_generation, Some((1, 3)));
        assert!(engine.durable_memory.generation.is_none());
        engine.state.authoritative.session.world_entry_revision = Some(StateRevision(4));
        let third = start_load(&mut engine, &mut channels);
        channels
            .result
            .try_send(MemoryResult::Loaded {
                binding: third,
                result: Ok(LoadedDeathRisks {
                    generation: 4,
                    records: vec![],
                }),
            })
            .unwrap();
        engine.service_durable_memory();
        assert_eq!(
            engine
                .safety
                .reconnect_death_risk_count(&engine.state.authoritative, Instant::now()),
            0,
            "confirmed generation change fences old local risk"
        );
    }
    #[test]
    fn failed_forget_never_rehydrates_old_generation_and_does_not_block_other_character() {
        let (mut engine, mut channels, mut out) = fixture();
        let first = start_load(&mut engine, &mut channels);
        let record = DeathRiskRecord::observed(
            42,
            engine.state.authoritative.position.player.unwrap(),
            wall_time_ms(),
        )
        .unwrap();
        channels
            .result
            .try_send(MemoryResult::Loaded {
                binding: first,
                result: Ok(LoadedDeathRisks {
                    generation: 4,
                    records: vec![record],
                }),
            })
            .unwrap();
        engine.service_durable_memory();
        engine.forget_durable_memory(RequestId(10));
        let request = channels.forget.try_recv().unwrap();
        channels
            .result
            .try_send(MemoryResult::Forgotten {
                request,
                result: Err("fixture failure".into()),
            })
            .unwrap();
        engine.service_durable_memory();
        assert!(matches!(
            out.try_recv(),
            Ok(WorkerToProxy::ReconnectMemoryForgotten(
                RequestId(10),
                MemoryForgetOutcome::LocalOnlyFailed
            ))
        ));
        for (entry, generation) in [(2, 3), (3, 4)] {
            engine.state.authoritative.session.world_entry_revision = Some(StateRevision(entry));
            let retry = start_load(&mut engine, &mut channels);
            channels
                .result
                .try_send(MemoryResult::Loaded {
                    binding: retry,
                    result: Ok(LoadedDeathRisks {
                        generation,
                        records: vec![record],
                    }),
                })
                .unwrap();
            engine.service_durable_memory();
            assert_eq!(engine.durable_memory.status, "forget_unresolved");
            assert_eq!(engine.durable_memory.forget_barriers[&1], Some(4));
        }
        assert_eq!(engine.durable_memory.status, "forget_unresolved");
        assert_eq!(
            engine
                .safety
                .reconnect_death_risk_count(&engine.state.authoritative, Instant::now()),
            0
        );
        assert!(engine.durable_memory.generation.is_none());
        // Another confirmed character can still load its own advisory memory.
        engine.state.authoritative.session.character_guid = Some(2);
        engine.state.authoritative.session.world_entry_revision = Some(StateRevision(2));
        let other = start_load(&mut engine, &mut channels);
        loaded(&mut engine, &mut channels, other, vec![record]);
        assert_eq!(engine.durable_memory.generation, Some(3));
        engine.state.authoritative.session.character_guid = Some(1);
        engine.state.authoritative.session.world_entry_revision = Some(StateRevision(3));
        let original = start_load(&mut engine, &mut channels);
        channels
            .result
            .try_send(MemoryResult::Loaded {
                binding: original,
                result: Ok(LoadedDeathRisks {
                    generation: 5,
                    records: vec![],
                }),
            })
            .unwrap();
        engine.service_durable_memory();
        assert_eq!(engine.durable_memory.generation, Some(5));
        assert!(!engine.durable_memory.forget_barriers.contains_key(&1));
    }
}
