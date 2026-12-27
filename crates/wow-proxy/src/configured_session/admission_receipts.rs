//! Bounded proxy-local actor admission evidence. Queue acceptance is not
//! an upstream write or a confirmed gameplay outcome.
use super::actor::WriterSessionId;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
use wow_control_proto::ActionTransportResult;
use wow_domain::{
    AccountId, ActionId, LaneId, MovementEpoch, OwnershipGeneration, WorkerGeneration,
};
use wow_infra::logging::structured::{DiagnosticLogger, DiagnosticStream};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AdmissionScope {
    pub(crate) account: AccountId,
    pub(crate) lane: LaneId,
    pub(crate) worker: WorkerGeneration,
    pub(crate) writer: WriterSessionId,
    pub(crate) world: u64,
    pub(crate) owner: OwnershipGeneration,
    pub(crate) epoch: MovementEpoch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionIdentity {
    pub(crate) scope: AdmissionScope,
    pub(crate) action: ActionId,
    pub(crate) sequence: u64,
}
impl AdmissionIdentity {
    pub(crate) fn trainer_key(
        self,
        trainer: wow_domain::EntityId,
        spell: u32,
    ) -> wow_control_proto::TrainerAdmissionKey {
        wow_control_proto::TrainerAdmissionKey {
            account: self.scope.account,
            lane: self.scope.lane,
            worker: self.scope.worker,
            writer: self.scope.writer.0,
            world: self.scope.world,
            owner: self.scope.owner,
            epoch: self.scope.epoch,
            action: self.action,
            sequence: self.sequence,
            trainer,
            spell,
        }
    }
    pub(crate) fn loot_key(
        self,
        target: wow_domain::EntityId,
        kind: wow_control_proto::PhysicalLootKind,
    ) -> wow_control_proto::LootAdmissionKey {
        wow_control_proto::LootAdmissionKey {
            account: self.scope.account,
            lane: self.scope.lane,
            worker: self.scope.worker,
            writer: self.scope.writer.0,
            world: self.scope.world,
            owner: self.scope.owner,
            epoch: self.scope.epoch,
            action: self.action,
            sequence: self.sequence,
            target,
            kind,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdmissionUnknown {
    RetentionElapsed,
    ScopeRetired,
    PendingCapacity,
    PrimaryWriteUnknown,
    AuxiliaryWriteUnknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AdmissionState {
    Prepared,
    Queued,
    Claimed,
    PrimaryStarted,
    PrimaryWritten,
    Written,
    RejectedBeforeQueue(String),
    RejectedBeforeWrite,
    Unknown(AdmissionUnknown),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteProgress {
    NotObserved,
    PrimaryStarted,
    PrimaryWritten,
    CompleteWritten,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AdmissionRecord {
    pub(crate) identity: AdmissionIdentity,
    pub(crate) state: AdmissionState,
    pub(crate) progress: WriteProgress,
    pub(crate) at: Instant,
}

#[derive(Clone)]
pub(crate) struct ReceiptAdmissionLedger(std::sync::Arc<std::sync::Mutex<AdmissionRecords>>);

struct AdmissionRecords {
    pending: VecDeque<AdmissionRecord>,
    terminal: VecDeque<AdmissionRecord>,
    pending_limit: usize,
    terminal_limit: usize,
    ttl: Duration,
}

impl Default for ReceiptAdmissionLedger {
    fn default() -> Self {
        Self::new(512, 256, Duration::from_secs(30))
    }
}

impl ReceiptAdmissionLedger {
    pub(crate) fn new(pending_limit: usize, terminal_limit: usize, ttl: Duration) -> Self {
        Self(std::sync::Arc::new(std::sync::Mutex::new(
            AdmissionRecords {
                pending: VecDeque::new(),
                terminal: VecDeque::new(),
                pending_limit,
                terminal_limit,
                ttl,
            },
        )))
    }

    /// The relay may consume the queue before the actor records its result.
    /// Make the exact immutable key visible before the actual try_send.
    pub(crate) fn prepare(&self, key: AdmissionIdentity, now: Instant) -> Vec<AdmissionRecord> {
        self.0.lock().unwrap().prepare(key, now)
    }

    pub(crate) fn record_queue(
        &self,
        key: AdmissionIdentity,
        result: &ActionTransportResult,
        now: Instant,
    ) -> Vec<AdmissionRecord> {
        self.0.lock().unwrap().record_queue(key, result, now)
    }

    pub(crate) fn reap(
        &self,
        current: Option<AdmissionScope>,
        now: Instant,
    ) -> Vec<AdmissionRecord> {
        self.0.lock().unwrap().reap(current, now)
    }

    fn claim(&self, key: AdmissionIdentity) -> (bool, Vec<AdmissionRecord>) {
        let now = Instant::now();
        let mut records = self.0.lock().unwrap();
        let ttl = records.ttl;
        let mut changes = records.retire_pending(now, |record| {
            (now.saturating_duration_since(record.at) >= ttl)
                .then_some(AdmissionUnknown::RetentionElapsed)
        });
        let Some(record) = records.pending.iter_mut().find(|record| {
            record.identity == key
                && matches!(
                    record.state,
                    AdmissionState::Prepared | AdmissionState::Queued
                )
        }) else {
            return (false, changes);
        };
        record.state = AdmissionState::Claimed;
        changes.push(record.clone());
        (true, changes)
    }

    fn writer_transition(
        &self,
        key: AdmissionIdentity,
        state: AdmissionState,
        progress: WriteProgress,
        now: Instant,
    ) -> Vec<AdmissionRecord> {
        let mut records = self.0.lock().unwrap();
        let ttl = records.ttl;
        let mut changes = records.retire_pending(now, |record| {
            (now.saturating_duration_since(record.at) >= ttl)
                .then_some(AdmissionUnknown::RetentionElapsed)
        });
        let Some(index) = records
            .pending
            .iter()
            .position(|record| record.identity == key)
        else {
            return changes;
        };
        use AdmissionState as S;
        use WriteProgress as P;
        let allowed = matches!(
            (&records.pending[index].state, &state, progress),
            (S::Claimed, S::PrimaryStarted, P::PrimaryStarted)
                | (S::Claimed, S::RejectedBeforeWrite, P::NotObserved)
                | (S::PrimaryStarted, S::PrimaryWritten, P::PrimaryWritten)
                | (S::PrimaryStarted, S::Written, P::CompleteWritten)
                | (
                    S::PrimaryStarted,
                    S::Unknown(AdmissionUnknown::PrimaryWriteUnknown),
                    P::PrimaryStarted
                )
                | (S::PrimaryWritten, S::Written, P::CompleteWritten)
                | (
                    S::PrimaryWritten,
                    S::Unknown(AdmissionUnknown::AuxiliaryWriteUnknown),
                    P::PrimaryWritten
                )
        );
        if !allowed {
            return changes;
        }
        if matches!(state, S::Written | S::RejectedBeforeWrite | S::Unknown(_)) {
            records.pending.remove(index);
            let record = AdmissionRecord {
                identity: key,
                state,
                progress,
                at: now,
            };
            records.retain_terminal(record.clone());
            changes.push(record);
        } else {
            let record = &mut records.pending[index];
            record.state = state;
            record.progress = progress;
            changes.push(record.clone());
        }
        changes
    }

    #[cfg(test)]
    pub(crate) fn get(&self, key: AdmissionIdentity) -> Option<AdmissionRecord> {
        self.0.lock().unwrap().find(key).cloned()
    }
}

impl AdmissionRecords {
    fn prepare(&mut self, key: AdmissionIdentity, now: Instant) -> Vec<AdmissionRecord> {
        let ttl = self.ttl;
        let mut changes = self.retire_pending(now, |record| {
            (now.saturating_duration_since(record.at) >= ttl)
                .then_some(AdmissionUnknown::RetentionElapsed)
        });
        if self.find(key).is_none() {
            self.push_pending(
                AdmissionRecord {
                    identity: key,
                    state: AdmissionState::Prepared,
                    progress: WriteProgress::NotObserved,
                    at: now,
                },
                now,
                &mut changes,
            );
        }
        changes
    }

    fn push_pending(
        &mut self,
        record: AdmissionRecord,
        now: Instant,
        changes: &mut Vec<AdmissionRecord>,
    ) {
        if self.pending_limit == 0 {
            let unknown = AdmissionRecord {
                identity: record.identity,
                state: AdmissionState::Unknown(AdmissionUnknown::PendingCapacity),
                progress: record.progress,
                at: now,
            };
            self.retain_terminal(unknown.clone());
            changes.push(unknown);
            return;
        }
        while self.pending.len() >= self.pending_limit {
            if let Some(oldest) = self.pending.pop_front() {
                let unknown = AdmissionRecord {
                    identity: oldest.identity,
                    state: AdmissionState::Unknown(AdmissionUnknown::PendingCapacity),
                    progress: oldest.progress,
                    at: now,
                };
                self.retain_terminal(unknown.clone());
                changes.push(unknown);
            }
        }
        self.pending.push_back(record.clone());
        changes.push(record);
    }

    // These local receipts are diagnostic only. Neither capacity nor expiry
    // changes gameplay admission or authorizes a retry.
    pub(crate) fn record_queue(
        &mut self,
        key: AdmissionIdentity,
        result: &ActionTransportResult,
        now: Instant,
    ) -> Vec<AdmissionRecord> {
        let ttl = self.ttl;
        let mut changes = self.retire_pending(now, |record| {
            (now.saturating_duration_since(record.at) >= ttl)
                .then_some(AdmissionUnknown::RetentionElapsed)
        });
        // Only the exact Prepared record may adopt its queue result.
        // Any already-queued or terminal record is immutable to duplicates.
        if let Some(index) = self
            .pending
            .iter()
            .position(|record| record.identity == key)
        {
            if self.pending[index].state != AdmissionState::Prepared {
                return changes;
            }
            match result {
                ActionTransportResult::Accepted => {
                    self.pending[index].state = AdmissionState::Queued;
                    changes.push(self.pending[index].clone());
                }
                ActionTransportResult::Rejected { reason } => {
                    self.pending.remove(index);
                    let record = AdmissionRecord {
                        identity: key,
                        state: AdmissionState::RejectedBeforeQueue(reason.clone()),
                        progress: WriteProgress::NotObserved,
                        at: now,
                    };
                    self.retain_terminal(record.clone());
                    changes.push(record);
                }
            }
            return changes;
        }
        // A missing key may have been evicted after becoming Unknown. Queue
        // replies are evidence only for a retained, exact Prepared admission;
        // never recreate an absent or already-terminal identity.
        changes
    }

    pub(crate) fn reap(
        &mut self,
        current: Option<AdmissionScope>,
        now: Instant,
    ) -> Vec<AdmissionRecord> {
        let ttl = self.ttl;
        self.retire_pending(now, |record| {
            if current != Some(record.identity.scope) {
                Some(AdmissionUnknown::ScopeRetired)
            } else if now.saturating_duration_since(record.at) >= ttl {
                Some(AdmissionUnknown::RetentionElapsed)
            } else {
                None
            }
        })
    }

    fn retire_pending(
        &mut self,
        now: Instant,
        mut reason: impl FnMut(&AdmissionRecord) -> Option<AdmissionUnknown>,
    ) -> Vec<AdmissionRecord> {
        let mut changes = Vec::new();
        let mut retained = VecDeque::new();
        while let Some(record) = self.pending.pop_front() {
            if let Some(reason) = reason(&record) {
                let record = AdmissionRecord {
                    identity: record.identity,
                    state: AdmissionState::Unknown(reason),
                    progress: record.progress,
                    at: now,
                };
                self.retain_terminal(record.clone());
                changes.push(record);
            } else {
                retained.push_back(record);
            }
        }
        self.pending = retained;
        changes
    }

    fn retain_terminal(&mut self, record: AdmissionRecord) {
        self.terminal.push_back(record);
        while self.terminal.len() > self.terminal_limit {
            self.terminal.pop_front();
        }
    }

    fn find(&self, key: AdmissionIdentity) -> Option<&AdmissionRecord> {
        self.pending
            .iter()
            .chain(self.terminal.iter())
            .find(|record| record.identity == key)
    }
}

pub(crate) fn record_admission_changes(
    diagnostics: &DiagnosticLogger,
    changes: Vec<AdmissionRecord>,
) {
    for record in changes {
        let identity = record.identity;
        let scope = identity.scope;
        let (phase, reason) = match &record.state {
            AdmissionState::Prepared => ("prepared", None),
            AdmissionState::Queued => ("queued", None),
            AdmissionState::Claimed => ("claimed", None),
            AdmissionState::PrimaryStarted => ("primary_started", None),
            AdmissionState::PrimaryWritten => ("primary_written", None),
            AdmissionState::Written => ("written", None),
            AdmissionState::RejectedBeforeQueue(reason) => {
                ("rejected_before_queue", Some(reason.as_str()))
            }
            AdmissionState::RejectedBeforeWrite => (
                "rejected_before_write",
                Some("no_primary_poll_after_unique_claim"),
            ),
            AdmissionState::Unknown(reason) => (
                "unknown",
                Some(match reason {
                    AdmissionUnknown::RetentionElapsed => "local_retention_elapsed",
                    AdmissionUnknown::ScopeRetired => "scope_retired",
                    AdmissionUnknown::PendingCapacity => "pending_capacity",
                    AdmissionUnknown::PrimaryWriteUnknown => "primary_write_uncertain",
                    AdmissionUnknown::AuxiliaryWriteUnknown => "required_auxiliary_write_uncertain",
                }),
            ),
        };
        diagnostics.record(DiagnosticStream::ProxySession, scope.lane, "worker_action_admission", serde_json::json!({
            "account_id": scope.account.get(), "lane_id": scope.lane.get(), "worker_generation": scope.worker.get(),
            "writer_session": scope.writer.0, "world_generation": scope.world, "action_id": identity.action.get(),
            "actor_sequence": identity.sequence, "ownership_generation": scope.owner.get(), "movement_epoch": scope.epoch.get(),
            "phase": phase, "reason": reason,
            "terminal": matches!(record.state, AdmissionState::Written | AdmissionState::RejectedBeforeQueue(_) | AdmissionState::RejectedBeforeWrite | AdmissionState::Unknown(_)),
            "upstream_write_confirmed": record.progress == WriteProgress::CompleteWritten,
            "primary_write_observed": matches!(record.progress, WriteProgress::PrimaryWritten | WriteProgress::CompleteWritten),
        }));
    }
}

/// Local delivery evidence; this never authorizes a gameplay retry or
/// changes whether an otherwise current command is written.
pub(crate) struct AdmissionDelivery {
    ledger: ReceiptAdmissionLedger,
    identity: AdmissionIdentity,
    diagnostics: DiagnosticLogger,
    claimed: bool,
    progress: WriteProgress,
    finished: bool,
    loot_terminal_sink: Option<Box<dyn Fn(wow_control_proto::LootSemanticPhase) + Send + Sync>>,
    trainer_terminal_sink:
        Option<Box<dyn Fn(wow_control_proto::TrainerAdmissionPhase) + Send + Sync>>,
}
impl AdmissionDelivery {
    pub(crate) fn new(
        ledger: ReceiptAdmissionLedger,
        identity: AdmissionIdentity,
        diagnostics: DiagnosticLogger,
    ) -> Self {
        let (claimed, changes) = ledger.claim(identity);
        record_admission_changes(&diagnostics, changes);
        Self {
            ledger,
            identity,
            diagnostics,
            claimed,
            progress: WriteProgress::NotObserved,
            finished: false,
            loot_terminal_sink: None,
            trainer_terminal_sink: None,
        }
    }
    pub(crate) fn with_loot_terminal_sink(
        mut self,
        sink: impl Fn(wow_control_proto::LootSemanticPhase) + Send + Sync + 'static,
    ) -> Self {
        self.loot_terminal_sink = Some(Box::new(sink));
        self
    }
    pub(crate) fn with_trainer_terminal_sink(
        mut self,
        sink: impl Fn(wow_control_proto::TrainerAdmissionPhase) + Send + Sync + 'static,
    ) -> Self {
        self.trainer_terminal_sink = Some(Box::new(sink));
        self
    }
    #[cfg(test)]
    pub(crate) fn claimed(&self) -> bool {
        self.claimed
    }
    fn transition(&self, state: AdmissionState) {
        if self.claimed {
            let changes =
                self.ledger
                    .writer_transition(self.identity, state, self.progress, Instant::now());
            if let Some(sink) = &self.loot_terminal_sink {
                for record in &changes {
                    if record.identity != self.identity {
                        continue;
                    }
                    match record.state {
                        AdmissionState::RejectedBeforeWrite => {
                            sink(wow_control_proto::LootSemanticPhase::RejectedBeforeWrite)
                        }
                        AdmissionState::Unknown(AdmissionUnknown::PrimaryWriteUnknown) => {
                            sink(wow_control_proto::LootSemanticPhase::PrimaryUnknown)
                        }
                        _ => {}
                    }
                }
            }
            if let Some(sink) = &self.trainer_terminal_sink {
                use wow_control_proto::TrainerAdmissionPhase as Phase;
                for record in &changes {
                    if record.identity != self.identity {
                        continue;
                    }
                    match record.state {
                        AdmissionState::Written => sink(Phase::Written),
                        AdmissionState::RejectedBeforeWrite => sink(Phase::RejectedBeforeWrite),
                        AdmissionState::Unknown(_) => sink(Phase::Unknown),
                        _ => {}
                    }
                }
            }
            record_admission_changes(&self.diagnostics, changes);
        }
    }
    pub(crate) fn primary_started(&mut self) {
        if self.finished || self.progress != WriteProgress::NotObserved {
            return;
        }
        self.progress = WriteProgress::PrimaryStarted;
        self.transition(AdmissionState::PrimaryStarted);
    }
    pub(crate) fn primary_result(&mut self, success: bool, auxiliary_required: bool) {
        if self.finished || self.progress != WriteProgress::PrimaryStarted {
            return;
        }
        if !success {
            self.transition(AdmissionState::Unknown(
                AdmissionUnknown::PrimaryWriteUnknown,
            ));
            self.finished = true;
        } else if auxiliary_required {
            self.progress = WriteProgress::PrimaryWritten;
            self.transition(AdmissionState::PrimaryWritten);
        } else {
            self.progress = WriteProgress::CompleteWritten;
            self.transition(AdmissionState::Written);
            self.finished = true;
        }
    }
    pub(crate) fn auxiliary_result(&mut self, success: bool) {
        if self.finished || self.progress != WriteProgress::PrimaryWritten {
            return;
        }
        if success {
            self.progress = WriteProgress::CompleteWritten;
            self.transition(AdmissionState::Written);
        } else {
            self.transition(AdmissionState::Unknown(
                AdmissionUnknown::AuxiliaryWriteUnknown,
            ));
        }
        self.finished = true;
    }
}
impl Drop for AdmissionDelivery {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        match self.progress {
            WriteProgress::NotObserved => self.transition(AdmissionState::RejectedBeforeWrite),
            WriteProgress::PrimaryStarted => self.transition(AdmissionState::Unknown(
                AdmissionUnknown::PrimaryWriteUnknown,
            )),
            WriteProgress::PrimaryWritten => self.transition(AdmissionState::Unknown(
                AdmissionUnknown::AuxiliaryWriteUnknown,
            )),
            WriteProgress::CompleteWritten => {}
        }
    }
}
