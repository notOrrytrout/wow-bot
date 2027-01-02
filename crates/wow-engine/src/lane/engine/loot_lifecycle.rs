//! Evidence-only confirmation and recovery for bot-owned loot. Silence is not
//! a server close and cannot confirm a collection or close a player's window.
use super::*;
use wow_state::LootOwnership;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CorpseAdmission {
    CreditedKill,
    ObservedDeath,
}

#[derive(Clone, Debug)]
pub(super) struct QueuedCorpse {
    pub(super) target: EntityId,
    pub(super) queued_at: Instant,
    pub(super) cached: Option<wow_state::entities::EntityState>,
    pub(super) credited_at: Option<Instant>,
    failed_release: Option<CorpseLootRequest>,
    tight_approach_failed: bool,
}
impl QueuedCorpse {
    pub(super) fn new(
        target: EntityId,
        queued_at: Instant,
        cached: Option<wow_state::entities::EntityState>,
        admission: CorpseAdmission,
    ) -> Self {
        Self {
            target,
            queued_at,
            cached,
            credited_at: (admission == CorpseAdmission::CreditedKill).then_some(queued_at),
            failed_release: None,
            tight_approach_failed: false,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
struct LootDeferralEvidence {
    character: Option<u64>,
    target_position: Option<WorldPosition>,
    target_health: Option<(u32, u32)>,
    target_ready: Option<(bool, bool)>,
    player_position: Option<WorldPosition>,
    free_slots: Option<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct LootDeferral {
    pub(super) attempts: u8,
    full_bag: bool,
    evidence: LootDeferralEvidence,
}

impl LootDeferral {
    fn blocks(self, actual: LootDeferralEvidence) -> bool {
        if self.full_bag {
            return !actual.free_slots.is_some_and(|slots| slots > 0)
                || actual.free_slots == self.evidence.free_slots;
        }
        let same_pose = |a: Option<WorldPosition>, b: Option<WorldPosition>| match (a, b) {
            (Some(a), Some(b)) => {
                a.map == b.map && a.point.distance(b.point) <= TIGHT_CORPSE_RETRY_RANGE
            }
            (_, None) => true, // Missing evidence does not authorize another request.
            _ => false,
        };
        self.evidence.character == actual.character
            && actual
                .target_health
                .is_none_or(|health| Some(health) == self.evidence.target_health)
            && actual
                .target_ready
                .is_none_or(|ready| Some(ready) == self.evidence.target_ready)
            && same_pose(self.evidence.target_position, actual.target_position)
            && same_pose(self.evidence.player_position, actual.player_position)
            && actual
                .free_slots
                .is_none_or(|slots| Some(slots) == self.evidence.free_slots)
    }
}

// A conservative, untried center approach, not a claimed realm loot radius.
pub(super) const TIGHT_CORPSE_RETRY_RANGE: f32 = 0.25;

#[derive(Clone, Copy, Debug)]
struct CorpseLootRequest {
    target: EntityId,
    action: ActionId,
    stamp: ValidityStamp,
    character: EntityId,
    loot_generation: u64,
    bot_generation: u64,
    // Operational position can be a fenced bot prediction; it is not a server receipt.
    approach: Option<(WorldPosition, WorldPosition)>,
    system_policy: bool,
    physical_context: QuestReceiptContext,
}

impl CorpseLootRequest {
    fn authority_matches(self, state: &LaneState) -> bool {
        state.runnable()
            && state.authoritative.session.in_world
            && state.authoritative.session.character_guid == Some(self.character.0)
            && state.authoritative.control.mover.is_none()
            && state.authoritative.transport.attached != Some(true)
            && ValidityStamp {
                state: state.stamp().state,
                ..self.stamp
            } == state.stamp()
    }
}

const CORPSE_QUEUE_CAPACITY: usize = 32;

#[derive(Clone, Copy)]
struct CorpseMovementHandoff {
    target: EntityId,
    handoff: MovementHandoff,
}

#[derive(Clone, Copy, Debug)]
struct TypedLootWindow {
    key: wow_control_proto::LootAdmissionKey,
    generation: u64,
    physical_revision: u64,
    physical_cleared: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LootCompletionWitness {
    target: EntityId,
    generation: u64,
    key: Option<wow_control_proto::LootAdmissionKey>,
}

#[derive(Default)]
pub(super) struct LootLifecycle {
    typed_window: Option<TypedLootWindow>,
    open: Option<(EntityId, u64)>,
    completed: Option<LootCompletionWitness>,
    uncertain: Option<EntityId>,
    movement_handoff: Option<CorpseMovementHandoff>,
    request: Option<CorpseLootRequest>,
}

impl LootLifecycle {
    #[cfg(test)]
    pub(super) fn observe(
        &mut self,
        inventory: &wow_state::inventory::InventoryState,
        observation: &ProtocolObservation,
        now: Instant,
    ) {
        self.observe_with_key(inventory, observation, now, None);
    }

    pub(super) fn observe_with_key(
        &mut self,
        inventory: &wow_state::inventory::InventoryState,
        observation: &ProtocolObservation,
        _now: Instant,
        key: Option<wow_control_proto::LootAdmissionKey>,
    ) {
        match observation {
            ProtocolObservation::LootOpened {
                target,
                ownership: LootOwnership::Bot,
            } => {
                // The reducer advances generation on each actual observed
                // open. There is no expiry of an unresolved window.
                self.open = Some((*target, inventory.bot_loot_generation.wrapping_add(1)));
                self.completed = None;
                self.uncertain = None;
            }
            ProtocolObservation::LootOpened {
                ownership: LootOwnership::Player,
                ..
            } => {
                self.typed_window = None;
                self.open = None;
                self.completed = None;
                self.uncertain = None;
            }
            ProtocolObservation::LootClosed {
                ownership: LootOwnership::Bot,
            } => {
                if inventory.current_loot_owner == Some(LootOwnership::Player) {
                    return;
                }
                if let Some((target, generation)) = self.open.take()
                    && inventory.current_loot == Some(target)
                    && inventory.current_loot_owner == Some(LootOwnership::Bot)
                    && inventory.bot_loot_generation == generation
                {
                    self.completed = Some(LootCompletionWitness {
                        target,
                        generation,
                        key,
                    });
                }
                self.uncertain = None;
            }
            ProtocolObservation::LootInterrupted {
                target,
                server_confirmed,
            } => {
                if self.open.is_some_and(|(id, _)| id == *target)
                    && inventory.current_loot == Some(*target)
                    && inventory.current_loot_owner == Some(LootOwnership::Bot)
                {
                    self.open = None;
                    self.completed = None;
                    self.uncertain = (!*server_confirmed).then_some(*target);
                }
                if *server_confirmed && self.uncertain == Some(*target) {
                    self.uncertain = None;
                }
            }
            ProtocolObservation::EntityRemoved { entity } => {
                if self
                    .typed_window
                    .is_some_and(|window| window.key.target == *entity)
                {
                    self.typed_window = None;
                }
                if self.open.is_some_and(|(target, _)| target == *entity) {
                    self.open = None;
                }
                if self.uncertain == Some(*entity) {
                    self.uncertain = None;
                }
            }
            ProtocolObservation::LeftWorld
            | ProtocolObservation::EnteredWorld { .. }
            | ProtocolObservation::WorldChanged { .. } => *self = Self::default(),
            _ => {}
        }
    }

    #[cfg(test)]
    pub(super) fn completed(&self, target: EntityId, baseline: u64) -> bool {
        self.completed
            .is_some_and(|witness| witness.target == target && witness.generation > baseline)
    }

    #[cfg(test)]
    pub(super) fn awaits_close(&self, target: EntityId, baseline: u64) -> bool {
        self.open
            .is_some_and(|(id, generation)| id == target && generation > baseline)
    }

    pub(super) fn closure_uncertain(&self) -> bool {
        self.uncertain.is_some()
    }

    pub(super) fn blocks_open(&self, inventory: &wow_state::inventory::InventoryState) -> bool {
        self.closure_uncertain() || inventory.current_loot.is_some()
    }
}

const LOOT_LOCAL_INTENT_CAP: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QuestLootPendingKind {
    Corpse,
    Item,
    QuestObject,
    Control,
    Interact,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct QuestLootOwner {
    target: EntityId,
    // Legacy direct-loot owner identity, not an expiry. Detached quest
    // interactions are identified by their exact action receipt instead.
    started: Option<Instant>,
    kind: QuestLootPendingKind,
}
impl QuestLootOwner {
    fn from_pending(pending: &PendingQuestAction) -> Option<Self> {
        use QuestLootPendingKind as K;
        let (target, started, kind) = match pending {
            PendingQuestAction::CorpseLoot {
                target, started, ..
            } => (*target, Some(*started), K::Corpse),
            PendingQuestAction::Loot {
                target, started, ..
            } => (*target, Some(*started), K::Item),
            PendingQuestAction::QuestObjectUse { target, .. } => (*target, None, K::QuestObject),
            PendingQuestAction::ControlActivation { target } => (*target, None, K::Control),
            PendingQuestAction::Interact { target } => (*target, None, K::Interact),
            _ => return None,
        };
        Some(Self {
            target,
            started,
            kind,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct LocalLootIntent {
    pub(super) action: ActionId,
    pub(super) stamp: ValidityStamp,
    pub(super) target: EntityId,
    pub(super) kind: wow_control_proto::PhysicalLootKind,
    pub(super) character: EntityId,
    pub(super) map: u32,
    pub(super) sent_at: Instant,
    physical_context: QuestReceiptContext,
    pub(super) binding: Option<wow_control_proto::LootAdmissionKey>,
    phase: Option<wow_control_proto::LootSemanticPhase>,
    physical_revision_before_revocation: Option<u64>,
    opened_generation: Option<u64>,
    quest_owner: Option<QuestLootOwner>,
}

impl LocalLootIntent {
    fn context_matches(&self, state: &LaneState, _now: Instant) -> bool {
        let stamp = state.stamp();
        self.stamp.worker == stamp.worker
            && self.stamp.ownership == stamp.ownership
            && self.stamp.movement == stamp.movement
            && self.stamp.mission == stamp.mission
            && self.stamp.permission == stamp.permission
            && state.authoritative.session.in_world
            && state.authoritative.session.character_guid == Some(self.character.0)
            && state
                .authoritative
                .position
                .player
                .is_some_and(|position| position.map == self.map)
    }
}

impl LaneEngine {
    /// All loot-opening commands share the physical admission fence,
    /// including direct corpse and interactive-object requests before their
    /// exact actor binding arrives. An empty older snapshot proves nothing.
    pub(super) fn local_loot_receipt_pending(&self) -> bool {
        use wow_control_proto::LootSemanticPhase as P;
        if self.loot_admission_intents.len() >= LOOT_LOCAL_INTENT_CAP
            && !self
                .loot_admission_intents
                .iter()
                .any(|intent| self.local_loot_history_evictable(intent))
        {
            return true;
        }
        self.loot_admission_intents.iter().any(|intent| {
            if !intent.physical_context.matches(&self.state)
                || matches!(
                    intent.phase,
                    Some(P::RejectedBeforeWrite | P::InitialRejected { .. } | P::Closed { .. })
                )
                || self.local_loot_writer_retired(intent)
            {
                return false;
            }
            let (Some(key), Some(physical)) = (intent.binding, self.physical_loot_snapshot) else {
                return true;
            };
            let last_write_revision = match intent.phase {
                Some(
                    P::PrimaryWritten { physical_revision }
                    | P::OpenObserved {
                        physical_revision, ..
                    },
                ) => physical_revision,
                Some(P::AuthorityRevoked) => match intent.physical_revision_before_revocation {
                    Some(revision) => revision,
                    None => return true,
                },
                _ => return true,
            };
            // A newer exact writer snapshot with no lease permits other
            // targets. It cannot prove collection or authorize reissuing the
            // same unresolved semantic request.
            !(physical.writer == key.writer
                && physical.revision > last_write_revision
                && physical.lease.is_none())
        })
    }

    fn local_loot_writer_retired(&self, intent: &LocalLootIntent) -> bool {
        intent.binding.map(|key| key.writer).is_some_and(|writer| {
            self.physical_loot_snapshot.is_some_and(|physical| {
                physical.writer > writer || (physical.writer == writer && !physical.active)
            })
        })
    }

    fn local_loot_history_evictable(&self, intent: &LocalLootIntent) -> bool {
        use wow_control_proto::LootSemanticPhase as P;
        !intent.physical_context.matches(&self.state)
            || self.local_loot_writer_retired(intent)
            || (matches!(
                intent.phase,
                Some(P::RejectedBeforeWrite | P::InitialRejected { .. } | P::Closed { .. })
            ) && !self
                .quest_semantic_receipts
                .iter()
                .any(|receipt| receipt.action == Some(intent.action)))
    }

    pub(super) fn capture_local_loot_intent(
        &self,
        action: &SendableAction,
    ) -> Option<LocalLootIntent> {
        let (target, kind) = wow_control_proto::physical_loot_request(action.command())?;
        Some(LocalLootIntent {
            action: action.id(),
            stamp: action.stamp(),
            target,
            kind,
            character: EntityId(
                self.state
                    .authoritative
                    .session
                    .character_guid
                    .filter(|guid| *guid != 0)?,
            ),
            map: self.state.authoritative.position.player?.map,
            sent_at: Instant::now(),
            physical_context: QuestReceiptContext::capture(&self.state),
            binding: None,
            phase: None,
            physical_revision_before_revocation: None,
            opened_generation: None,
            quest_owner: None,
        })
    }

    fn prune_local_loot_intents(&mut self, _now: Instant) {
        let state = &self.state;
        self.loot_admission_intents
            .retain(|intent| intent.physical_context.matches(state));
    }

    pub(super) fn record_local_loot_sent(&mut self, intent: Option<LocalLootIntent>) {
        let Some(mut intent) = intent else {
            return;
        };
        let now = Instant::now();
        self.prune_local_loot_intents(now);
        if self
            .loot_admission_intents
            .iter()
            .any(|record| record.action == intent.action)
        {
            return;
        }
        // Record only the actual local Sent boundary, not a reservation or
        // time spent waiting for the bounded worker output permit.
        intent.sent_at = now;
        while self.loot_admission_intents.len() >= LOOT_LOCAL_INTENT_CAP {
            let Some(index) = self
                .loot_admission_intents
                .iter()
                .position(|record| self.local_loot_history_evictable(record))
            else {
                // Admission prevents this case. If an unexpected actual send
                // still arrives, retaining its receipt is safer than dropping
                // an unresolved physical fence.
                self.diagnostic(
                    DiagnosticStream::Transition,
                    "loot_intent_capacity_unexpected_send",
                    serde_json::json!({"action_id":intent.action.get()}),
                );
                break;
            };
            self.loot_admission_intents.remove(index);
        }
        self.latest_loot_semantic_action = Some(intent.action);
        self.loot_admission_intents.push_back(intent);
    }

    pub(super) fn mark_quest_loot_owner(
        &mut self,
        action: ActionId,
        command: &GameplayCommand,
        pending: &PendingQuestAction,
    ) {
        let Some((target, kind)) = wow_control_proto::physical_loot_request(command) else {
            return;
        };
        let Some(owner) =
            QuestLootOwner::from_pending(pending).filter(|owner| owner.target == target)
        else {
            return;
        };
        if let Some(intent) = self.loot_admission_intents.iter_mut().find(|intent| {
            intent.action == action
                && Some(action) == self.latest_loot_semantic_action
                && intent.target == target
                && intent.kind == kind
        }) {
            intent.quest_owner = Some(owner);
        }
    }

    fn detached_loot_pending(
        &self,
        key: wow_control_proto::LootAdmissionKey,
    ) -> Option<&PendingQuestAction> {
        self.quest_semantic_receipts
            .iter()
            .find(|receipt| {
                receipt.action == Some(key.action)
                    && receipt.context.matches(&self.state)
                    && QuestLootOwner::from_pending(&receipt.pending)
                        .is_some_and(|owner| owner.target == key.target)
            })
            .map(|receipt| &receipt.pending)
    }

    pub(super) fn exact_pending_quest_loot_matches(
        &self,
        key: wow_control_proto::LootAdmissionKey,
    ) -> bool {
        let intent = self.loot_admission_intents.iter().find(|intent| {
            intent.binding == Some(key)
                && Some(intent.action) == self.latest_loot_semantic_action
                && intent.physical_context.matches(&self.state)
        });
        intent
            .and_then(|intent| intent.quest_owner)
            .is_some_and(|owner| {
                self.detached_loot_pending(key)
                    .and_then(QuestLootOwner::from_pending)
                    == Some(owner)
                    || (intent
                        .is_some_and(|intent| intent.context_matches(&self.state, Instant::now()))
                        && self
                            .pending_quest_action
                            .as_ref()
                            .and_then(QuestLootOwner::from_pending)
                            == Some(owner))
            })
    }

    fn pending_accepts_loot_key(&self, key: wow_control_proto::LootAdmissionKey) -> bool {
        if !self.exact_pending_quest_loot_matches(key) {
            return false;
        }
        let pending = self
            .detached_loot_pending(key)
            .or(self.pending_quest_action.as_ref());
        match key.kind {
            wow_control_proto::PhysicalLootKind::Direct => matches!(
                pending,
                Some(PendingQuestAction::CorpseLoot { .. } | PendingQuestAction::Loot { .. })
            ),
            wow_control_proto::PhysicalLootKind::QuestObject => {
                matches!(pending, Some(PendingQuestAction::CorpseLoot { .. }))
            }
            _ => false,
        }
    }

    pub(super) fn pending_loot_completed(&self, target: EntityId, baseline: u64) -> bool {
        self.loot_admission_intents.iter().any(|intent| {
            use wow_control_proto::LootSemanticPhase as P;
            intent.target == target
                && intent.opened_generation.is_some_and(|g| g > baseline)
                && matches!(
                    intent.phase,
                    Some(P::Closed {
                        collection_complete: true,
                        ..
                    })
                )
                && intent
                    .binding
                    .is_some_and(|key| self.detached_loot_pending(key).is_some())
        }) || self.loot_lifecycle.completed.is_some_and(|witness| {
            witness.target == target
                && witness.generation > baseline
                && witness
                    .key
                    .is_none_or(|key| self.pending_accepts_loot_key(key))
        })
    }

    pub(super) fn pending_loot_awaits_close(&self, target: EntityId, baseline: u64) -> bool {
        self.loot_lifecycle.open.is_some_and(|(id, generation)| {
            id == target
                && generation > baseline
                && self.loot_lifecycle.typed_window.is_none_or(|window| {
                    window.generation == generation && self.pending_accepts_loot_key(window.key)
                })
        })
    }

    pub(super) fn exact_direct_loot_request_matches(
        &self,
        key: wow_control_proto::LootAdmissionKey,
    ) -> bool {
        key.kind == wow_control_proto::PhysicalLootKind::Direct
            && self.loot_lifecycle.request.is_some_and(|request| {
                request.action == key.action
                    && request.target == key.target
                    && request.physical_context.matches(&self.state)
            })
    }

    pub(super) fn bind_loot_queue(&mut self, binding: wow_control_proto::LootQueueBinding) {
        self.prune_local_loot_intents(Instant::now());
        let key = binding.key;
        let current_writer = self.physical_loot_snapshot.is_some_and(|physical| {
            physical.active
                && physical.account == key.account
                && physical.writer == key.writer
                && physical.lane == key.lane
                && physical.worker == key.worker
        });
        let admissible = current_writer
            && key.lane == self.state.lane
            && key.worker == self.state.worker
            && key.writer != 0
            && key.world != 0
            && key.sequence != 0
            && key.action.get() != 0
            && key.worker == binding.submitted_stamp.worker
            && key.owner == binding.submitted_stamp.ownership
            && key.epoch == binding.submitted_stamp.movement
            && self.loot_queue_highwater.is_none_or(|(writer, sequence)| {
                writer < key.writer || (writer == key.writer && sequence < key.sequence)
            });
        let matched = admissible
            && self
                .loot_admission_intents
                .iter_mut()
                .find(|intent| {
                    intent.action == key.action
                        && intent.physical_context.matches(&self.state)
                        && intent.stamp == binding.submitted_stamp
                        && intent.target == key.target
                        && intent.kind == key.kind
                        && intent.binding.is_none()
                })
                .is_some_and(|intent| {
                    intent.binding = Some(key);
                    true
                });
        if matched {
            self.loot_queue_highwater = Some((key.writer, key.sequence));
        }
        self.diagnostic(
            DiagnosticStream::Transition,
            "loot_queue_binding",
            serde_json::json!({
                "action_id":key.action.get(),"target":key.target.get(),
                "kind":format!("{:?}",key.kind),"writer_session":key.writer,
                "world_generation":key.world,"actor_sequence":key.sequence,
                "ownership_generation":key.owner.get(),"movement_epoch":key.epoch.get(),
                "matched":matched,"upstream_write_confirmed":false,
            }),
        );
    }

    // Translate only independently validated ordered exact phases into the
    // existing observation/reducer path. The latest actor-bound local Sent
    // intent owns semantic effects; never re-adopt an older retained intent.
    pub(super) fn observe_exact_loot_semantic(
        &mut self,
        event: wow_control_proto::LootSemanticEvent,
    ) -> Option<ProtocolObservation> {
        use wow_control_proto::{
            LootInitialRejection as R, LootSemanticPhase as P, PhysicalLootKind as K,
        };
        self.prune_local_loot_intents(Instant::now());
        let key = event.key;
        if !self.physical_loot_snapshot.is_some_and(|physical| {
            physical.active
                && physical.account == key.account
                && physical.lane == key.lane
                && physical.worker == key.worker
                && physical.writer == key.writer
        }) {
            return None;
        }
        let index = self.loot_admission_intents.iter().position(|intent| {
            intent.binding == Some(key) && intent.physical_context.matches(&self.state)
        })?;
        let previous = self.loot_admission_intents[index].phase;
        let ordered = match (previous, event.phase) {
            (None, P::PrimaryWritten { physical_revision }) => physical_revision != 0,
            (None, P::RejectedBeforeWrite | P::PrimaryUnknown | P::AuthorityRevoked) => true,
            (
                Some(P::PrimaryWritten {
                    physical_revision: old,
                }),
                P::OpenObserved {
                    physical_revision: new,
                    loot_type,
                },
            ) => new > old && key.kind.supports_open_type(loot_type),
            (
                Some(P::PrimaryWritten {
                    physical_revision: old,
                }),
                P::InitialRejected {
                    physical_revision: new,
                    ..
                },
            ) => new > old,
            (
                Some(P::OpenObserved {
                    physical_revision: old,
                    ..
                }),
                P::Closed {
                    physical_revision: new,
                    ..
                },
            ) => new > old,
            (Some(P::PrimaryWritten { .. } | P::OpenObserved { .. }), P::AuthorityRevoked) => true,
            _ => false,
        };
        if !ordered {
            return None;
        }
        if Some(key.action) != self.latest_loot_semantic_action {
            // Keep older detached exact receipt settlement, but never allow
            // it to change the current inventory window or successor intent.
            if self.detached_loot_pending(key).is_some()
                && matches!(
                    event.phase,
                    P::RejectedBeforeWrite | P::InitialRejected { .. } | P::Closed { .. }
                )
            {
                self.loot_admission_intents[index].phase = Some(event.phase);
                if matches!(event.phase, P::RejectedBeforeWrite) {
                    self.quest_transport_result(key.action, false);
                }
            }
            return None;
        }
        match event.phase {
            P::OpenObserved {
                physical_revision, ..
            } => {
                let inventory = &self.state.authoritative.inventory;
                if inventory.current_loot.is_some()
                    || self.loot_lifecycle.open.is_some()
                    || self.loot_lifecycle.uncertain.is_some()
                {
                    return None;
                }
                let generation = inventory.bot_loot_generation.wrapping_add(1);
                self.loot_admission_intents[index].opened_generation = Some(generation);
                self.loot_lifecycle.typed_window = Some(TypedLootWindow {
                    key,
                    generation,
                    physical_revision,
                    physical_cleared: false,
                });
            }
            P::Closed {
                collection_complete,
                ..
            } => {
                let inventory = &self.state.authoritative.inventory;
                let window = self
                    .loot_lifecycle
                    .typed_window
                    .filter(|window| window.key == key)?;
                if window.physical_cleared {
                    // Physical snapshot can arrive ahead of semantic close. The
                    // exact result settles only this retained action, without
                    // closing a newer inventory window or incrementing a generation.
                    self.loot_admission_intents[index].phase = Some(event.phase);
                    if collection_complete && inventory.current_loot.is_none() {
                        self.loot_lifecycle.completed = Some(LootCompletionWitness {
                            target: key.target,
                            generation: window.generation,
                            key: Some(key),
                        });
                    }
                    self.loot_lifecycle.typed_window = None;
                    return None;
                }
                if !(inventory.current_loot == Some(key.target)
                    && inventory.current_loot_owner == Some(LootOwnership::Bot)
                    && inventory.bot_loot_generation == window.generation
                    && self
                        .loot_lifecycle
                        .open
                        .is_some_and(|(target, generation)| {
                            target == key.target && generation == window.generation
                        }))
                {
                    return None;
                }
                self.loot_lifecycle.typed_window = None;
            }
            _ => {}
        }
        if matches!(event.phase, P::AuthorityRevoked) {
            self.loot_admission_intents[index].physical_revision_before_revocation = match previous
            {
                Some(
                    P::PrimaryWritten { physical_revision }
                    | P::OpenObserved {
                        physical_revision, ..
                    },
                ) => Some(physical_revision),
                _ => None,
            };
        }
        self.loot_admission_intents[index].phase = Some(event.phase);
        match event.phase {
            P::PrimaryWritten { .. } | P::PrimaryUnknown => None,
            P::AuthorityRevoked => {
                if self
                    .loot_lifecycle
                    .open
                    .is_some_and(|(target, _)| target == key.target)
                {
                    self.loot_lifecycle.uncertain = Some(key.target);
                }
                None
            }
            P::RejectedBeforeWrite => {
                if self.exact_pending_quest_loot_matches(key) {
                    if self
                        .quest_semantic_receipts
                        .iter()
                        .any(|receipt| receipt.action == Some(key.action))
                    {
                        self.quest_transport_result(key.action, false);
                    } else {
                        self.pending_quest_action = None;
                    }
                }
                if self.exact_direct_loot_request_matches(key) {
                    self.loot_request_transport_result(key.action, false);
                }
                if self.debug_loot_action_matches(key.action) {
                    self.finish_debug_action(
                        "transport_rejected",
                        "exact_loot_rejected_before_write",
                    );
                }
                if key.kind == K::Skin
                    && self
                        .attempted_skinning
                        .get(&key.target)
                        .is_some_and(|attempt| {
                            attempt.action == key.action && attempt.context.matches(&self.state)
                        })
                {
                    self.attempted_skinning.remove(&key.target);
                }
                None
            }
            P::OpenObserved { .. } => Some(ProtocolObservation::LootOpened {
                target: key.target,
                ownership: LootOwnership::Bot,
            }),
            P::Closed {
                collection_complete: true,
                ..
            } => Some(ProtocolObservation::LootClosed {
                ownership: LootOwnership::Bot,
            }),
            P::Closed {
                collection_complete: false,
                ..
            } => Some(ProtocolObservation::LootInterrupted {
                target: key.target,
                server_confirmed: true,
            }),
            P::InitialRejected { form, .. } => {
                if self.exact_direct_loot_request_matches(key)
                    && self.loot_lifecycle.request.is_some_and(|request| {
                        !request.system_policy || self.exact_pending_quest_loot_matches(key)
                    })
                {
                    return Some(match form {
                        R::ReleaseForm => ProtocolObservation::LootReleasedWithoutWindow {
                            target: key.target,
                            action: key.action,
                        },
                        R::TypeZero { error } => ProtocolObservation::LootRejected {
                            target: key.target,
                            loot_type: 0,
                            error,
                        },
                    });
                }
                if self.debug_loot_action_matches(key.action) && key.kind != K::Direct {
                    self.observe_debug_action(&ProtocolObservation::LootRejected {
                        target: key.target,
                        loot_type: 0,
                        error: match form {
                            R::TypeZero { error } => error,
                            R::ReleaseForm => None,
                        },
                    });
                }
                // No generic target-only failure for indirect quest/gather/
                // skin/fishing. Only exact actual evidence can settle it.
                None
            }
        }
    }

    pub(super) fn note_corpse_loot_sent(
        &mut self,
        action: ActionId,
        stamp: ValidityStamp,
        target: EntityId,
        system_policy: bool,
    ) {
        let state = &self.state.authoritative;
        let Some(character) = state.session.character_guid.map(EntityId) else {
            return;
        };
        let approach = if !state.position.moving
            && state.control.mover.is_none()
            && matches!(
                state.position.provenance,
                MovementProvenance::Server | MovementProvenance::BotPrediction
            ) {
            state
                .position
                .player
                .zip(
                    state
                        .entities
                        .0
                        .get(&target)
                        .and_then(|e| e.is_dead().then_some(e.position).flatten()),
                )
                .filter(|(player, victim)| {
                    player.map == victim.map && player.point.is_finite() && victim.point.is_finite()
                })
        } else {
            None
        };
        self.loot_lifecycle.request = Some(CorpseLootRequest {
            target,
            action,
            stamp,
            character,
            loot_generation: state.inventory.loot_generation,
            bot_generation: state.inventory.bot_loot_generation,
            approach,
            system_policy,
            physical_context: QuestReceiptContext::capture(&self.state),
        });
    }

    pub(super) fn loot_request_transport_result(&mut self, action: ActionId, accepted: bool) {
        if !accepted
            && let Some(intent) = self
                .loot_admission_intents
                .iter_mut()
                .find(|intent| intent.action == action && intent.phase.is_none())
        {
            intent.phase = Some(wow_control_proto::LootSemanticPhase::RejectedBeforeWrite);
        }
        if !accepted
            && self
                .loot_lifecycle
                .request
                .is_some_and(|request| request.action == action)
        {
            self.loot_lifecycle.request = None;
        }
    }

    pub(super) fn clear_generic_loot_request(&mut self, target: EntityId) {
        if self
            .loot_lifecycle
            .request
            .is_some_and(|request| request.target == target)
        {
            self.loot_lifecycle.request = None;
            if let Some(queued) = self
                .post_combat_loot
                .iter_mut()
                .find(|queued| queued.target == target)
            {
                queued.failed_release = None;
            }
        }
    }

    pub(super) fn match_no_window_release(&mut self, target: EntityId, action: ActionId) -> bool {
        let Some(request) = self
            .loot_lifecycle
            .request
            .filter(|request| request.target == target && request.action == action)
        else {
            return false;
        };
        self.loot_lifecycle.request = None;
        let inventory = &self.state.authoritative.inventory;
        if !request.physical_context.matches(&self.state)
            || (request.system_policy && !request.authority_matches(&self.state))
            || inventory.current_loot.is_some()
            || inventory.loot_generation != request.loot_generation
            || inventory.bot_loot_generation != request.bot_generation
        {
            return false;
        }
        let pending = self
            .quest_semantic_receipts
            .iter()
            .find(|receipt| receipt.action == Some(action) && receipt.context.matches(&self.state))
            .map(|receipt| &receipt.pending)
            .or(self.pending_quest_action.as_ref());
        if request.system_policy
            && !matches!(pending, Some(PendingQuestAction::CorpseLoot { target: id, .. } | PendingQuestAction::Loot { target: id, .. }) if *id == target)
        {
            return false;
        }
        if request.system_policy
            && request.authority_matches(&self.state)
            && request.approach.is_some()
            && matches!(pending, Some(PendingQuestAction::CorpseLoot { target: id, baseline_generation, .. }) if *id == target && *baseline_generation == request.bot_generation)
            && let Some(queued) = self
                .post_combat_loot
                .iter_mut()
                .find(|queued| queued.target == target)
        {
            queued.failed_release = Some(request);
            self.corpses_ready_to_loot.remove(&target);
        }
        true
    }

    // Only the same concrete victim location can inherit a tighter attempt.
    // A changed location is a new approach under the ordinary range checks.
    fn same_failed_corpse_approach(
        &self,
        queued: &QueuedCorpse,
    ) -> Option<(WorldPosition, WorldPosition)> {
        let request = queued.failed_release?;
        if !request.authority_matches(&self.state) {
            return None;
        }
        let (player, victim) = request.approach?;
        let current = self
            .state
            .authoritative
            .entities
            .0
            .get(&queued.target)
            .filter(|entity| entity.is_dead())
            .and_then(|entity| entity.position);
        // Missing current evidence cannot justify a different attempt.
        if current.is_some_and(|position| {
            position.map == victim.map
                && position.point.distance(victim.point) > TIGHT_CORPSE_RETRY_RANGE
        }) {
            return None;
        }
        Some((player, victim))
    }

    pub(super) fn mark_tight_corpse_approach_failed(&mut self, target: EntityId) -> bool {
        if let Some(queued) = self
            .post_combat_loot
            .iter_mut()
            .find(|queued| queued.target == target && queued.failed_release.is_some())
            && !queued.tight_approach_failed
        {
            queued.tight_approach_failed = true;
            return true;
        }
        false
    }

    fn release_retry_available(&self, queued: &QueuedCorpse) -> bool {
        if queued.tight_approach_failed {
            return true;
        }
        let Some((player, victim)) = self.same_failed_corpse_approach(queued) else {
            return true;
        };
        self.state
            .authoritative
            .entities
            .0
            .get(&queued.target)
            .is_some_and(|entity| entity.is_dead() && entity.position.is_some())
            && player.point.distance(victim.point) > TIGHT_CORPSE_RETRY_RANGE
    }

    pub(super) fn tight_corpse_retry_range(&self, target: EntityId) -> Option<f32> {
        let queued = self
            .post_combat_loot
            .iter()
            .find(|queued| queued.target == target)?;
        if queued.tight_approach_failed {
            return None;
        }
        let (player, victim) = self.same_failed_corpse_approach(queued)?;
        (player.point.distance(victim.point) > TIGHT_CORPSE_RETRY_RANGE)
            .then_some(TIGHT_CORPSE_RETRY_RANGE)
    }

    pub(super) fn corpse_release_retry_blocked(&self, target: EntityId) -> bool {
        self.post_combat_loot
            .iter()
            .find(|queued| queued.target == target)
            .is_some_and(|queued| !self.release_retry_available(queued))
    }

    pub(super) fn queue_post_combat_corpse(
        &mut self,
        target: EntityId,
        corpse: Option<wow_state::entities::EntityState>,
        admission: CorpseAdmission,
    ) -> bool {
        if !self.state.mission.permissions.contains(PermissionSet::LOOT)
            || self.looted_corpses.contains(&target)
            || corpse.as_ref().is_some_and(|entity| {
                matches!(
                    entity.kind,
                    wow_state::entities::EntityKind::Player
                        | wow_state::entities::EntityKind::GameObject
                )
            })
        {
            return false;
        }
        let now = Instant::now();
        if let Some(queued) = self
            .post_combat_loot
            .iter_mut()
            .find(|queued| queued.target == target)
        {
            if corpse.is_some() {
                queued.cached = corpse;
            }
            if admission == CorpseAdmission::CreditedKill && queued.credited_at.is_none() {
                queued.credited_at = Some(now);
            }
            return true;
        }
        if self.post_combat_loot.len() >= CORPSE_QUEUE_CAPACITY {
            let evictable = self
                .post_combat_loot
                .iter()
                .filter(|queued| {
                    !self
                        .loot_lifecycle
                        .request
                        .is_some_and(|r| r.target == queued.target)
                        && !self
                            .loot_lifecycle
                            .movement_handoff
                            .is_some_and(|h| h.target == queued.target)
                        && !self.physical_loot_snapshot.is_some_and(|p| {
                            p.lease.is_some_and(|lease| lease.target == queued.target)
                        })
                        && !self.quest_semantic_receipts.iter().any(|receipt| {
                            QuestLootOwner::from_pending(&receipt.pending)
                                .is_some_and(|owner| owner.target == queued.target)
                        })
                })
                .min_by_key(|queued| queued.queued_at)
                .map(|queued| queued.target);
            let Some(old) = evictable else {
                return false;
            };
            self.remove_queued_corpse(old);
            self.diagnostic(
                DiagnosticStream::Transition,
                "post_combat_corpse_capacity",
                serde_json::json!({"retired":old, "new":target}),
            );
        }
        self.post_combat_loot
            .push_back(QueuedCorpse::new(target, now, corpse, admission));
        true
    }

    pub(super) fn remove_queued_corpse(&mut self, target: EntityId) {
        if self
            .loot_lifecycle
            .request
            .is_some_and(|request| request.target == target)
        {
            self.loot_lifecycle.request = None;
        }
        self.post_combat_loot
            .retain(|queued| queued.target != target);
        self.corpses_ready_to_loot.remove(&target);
        if self
            .loot_lifecycle
            .movement_handoff
            .is_some_and(|handoff| handoff.target == target)
        {
            self.loot_lifecycle.movement_handoff = None;
        }
    }

    /// The existing lifecycle is the confirmation authority even if urgent
    /// combat cleared the pending action before its matching close arrived.
    pub(super) fn confirm_interrupted_corpse_loot(&mut self, observation: &ProtocolObservation) {
        if !matches!(
            observation,
            ProtocolObservation::LootClosed {
                ownership: LootOwnership::Bot
            }
        ) {
            return;
        }
        let inventory = &self.state.authoritative.inventory;
        let Some(target) = inventory.current_loot else {
            return;
        };
        if inventory.current_loot_owner != Some(LootOwnership::Bot)
            || !self.loot_lifecycle.completed.is_some_and(|witness| {
                witness.target == target
                    && witness.generation == inventory.bot_loot_generation
                    && witness.key.is_none_or(|key| {
                        key.kind == wow_control_proto::PhysicalLootKind::Direct
                            && Some(key.action) == self.latest_loot_semantic_action
                            && self.loot_admission_intents.iter().any(|intent| {
                                intent.binding == Some(key)
                                    && intent.context_matches(&self.state, Instant::now())
                            })
                    })
            })
            || !self
                .post_combat_loot
                .iter()
                .any(|queued| queued.target == target)
            || matches!(self.pending_quest_action, Some(PendingQuestAction::CorpseLoot { target: pending, .. } | PendingQuestAction::Loot { target: pending, .. }) if pending == target)
            || self.quest_semantic_receipts.iter().any(|receipt| receipt.context.matches(&self.state)
                && matches!(&receipt.pending, PendingQuestAction::CorpseLoot { target: pending, .. } | PendingQuestAction::Loot { target: pending, .. } if *pending == target))
        {
            return;
        }
        self.watch_progress(ProgressActivity::Loot, target, ProgressOutcome::Confirmed);
        self.looted_corpses.insert(target);
        self.remove_queued_corpse(target);
    }

    fn queued_corpse_staleness(
        &self,
        queued: &QueuedCorpse,
        _now: Instant,
    ) -> Option<&'static str> {
        let target = queued.target;
        let observed = self.state.authoritative.entities.0.get(&target);
        if self.looted_corpses.contains(&target) {
            Some("already_looted")
        } else if observed.is_some_and(|entity| {
            entity.health.is_some_and(|(hp, _)| hp > 0)
                || matches!(
                    entity.kind,
                    wow_state::entities::EntityKind::Player
                        | wow_state::entities::EntityKind::GameObject
                )
        }) {
            Some("observed_live_or_wrong_kind")
        } else if observed
            .or(queued.cached.as_ref())
            .and_then(|entity| entity.position)
            .zip(self.active_mover_position().map(|position| position.map))
            .is_some_and(|(position, map)| position.map != map)
        {
            Some("map_changed")
        } else {
            None
        }
    }

    fn corpse_storage_blocked(&self) -> bool {
        let inventory = &self.state.authoritative.inventory;
        (inventory.free_slots_authoritative && inventory.free_slots == 0)
            || !self.bag_full_loot_targets.is_empty()
    }
    fn corpse_spatial_work_permitted(&self, target: EntityId) -> bool {
        if self.movement_permission_allows(PlanOrigin::SystemPolicy) {
            return true;
        }
        let snapshot = self.snapshot_with_post_combat_corpse(
            Snapshot::from_state(&self.state.authoritative),
            target,
        );
        if snapshot.state.position.moving
            || !matches!(
                snapshot.state.position.provenance,
                MovementProvenance::Server | MovementProvenance::BotPrediction
            )
            || crate::action::spatial::is_in_range(&snapshot, &GameplayCommand::Loot(target))
                != Some(true)
        {
            return false;
        }
        self.tight_corpse_retry_range(target).is_none_or(|range| {
            crate::action::spatial::active_mover(&snapshot)
                .zip(crate::action::spatial::target_position(&snapshot, target))
                .is_some_and(|(mover, victim)| {
                    mover.map == victim.map && mover.point.distance(victim.point) <= range
                })
        })
    }

    fn queued_corpse_available(&self, queued: &QueuedCorpse, now: Instant) -> bool {
        self.queued_corpse_staleness(queued, now).is_none()
            && self.corpse_spatial_work_permitted(queued.target)
            && self.release_retry_available(queued)
            && !self.arrival_target_deferred(queued.target, now)
            && !self.loot_target_deferred(queued.target)
            && !self.pending_loot_unresolved(
                queued.target,
                self.state.authoritative.inventory.bot_loot_generation,
            )
    }
    fn queued_corpse_ready(&self, queued: &QueuedCorpse, now: Instant) -> bool {
        self.queued_corpse_available(queued, now)
            && (self
                .state
                .authoritative
                .entities
                .0
                .get(&queued.target)
                .is_some_and(|entity| entity.is_dead())
                || queued
                    .cached
                    .as_ref()
                    .is_some_and(|entity| entity.is_dead()))
    }
    fn ready_post_combat_corpse(&self, now: Instant, exact: Option<EntityId>) -> Option<EntityId> {
        let ready = |queued: &QueuedCorpse| {
            exact.is_none_or(|id| id == queued.target) && self.queued_corpse_ready(queued, now)
        };
        self.post_combat_loot
            .iter()
            .find(|queued| self.corpses_ready_to_loot.contains(&queued.target) && ready(queued))
            .or_else(|| self.post_combat_loot.iter().find(|queued| ready(queued)))
            .map(|queued| queued.target)
    }
    fn credited_observation_wait(&self, queued: &QueuedCorpse, now: Instant) -> bool {
        queued.credited_at.is_some()
            && self.queued_corpse_available(queued, now)
            && !self.queued_corpse_ready(queued, now)
    }

    pub(super) fn selected_pending_loot_approach(&self, snapshot: &Snapshot, now: Instant) -> bool {
        let Some(route) = self.selected_pending_owned_approach() else {
            return false;
        };
        let Some(GameplayCommand::Loot(target)) = route.resume.as_ref() else {
            return false;
        };
        if !self.state.mission.permissions.contains(PermissionSet::LOOT)
            || !self.global_corpse_safety_allowed(snapshot)
            || self.player_combat_flag()
            || self.own_active_cast(Millis::wall_clock_now().0)
            || self.corpse_storage_blocked()
            || !route.destination_map_known
            || self
                .active_mover_position()
                .is_none_or(|player| player.map != route.destination.map)
        {
            return false;
        }
        match route.resume_pending.as_ref() {
            Some(PendingQuestAction::CorpseLoot {
                target: pending, ..
            }) if pending == target => {
                self.ready_post_combat_corpse(now, Some(*target)) == Some(*target)
            }
            Some(PendingQuestAction::Loot {
                target: pending, ..
            }) if pending == target => {
                !self.collection_work_no_longer_needed(&route.work.key)
                    && snapshot.state.entities.0.get(target).is_some_and(|entity| {
                        wow_policy::economy::loot::can_attempt_observed_loot(entity)
                            && entity
                                .position
                                .is_some_and(|position| position.map == route.destination.map)
                    })
            }
            _ => false,
        }
    }

    fn global_corpse_safety_allowed(&self, snapshot: &Snapshot) -> bool {
        let state = &snapshot.state;
        !self.player_is_dead()
            && !self.lane_ground_airborne()
            && state.control.mover.is_none()
            && state.transport.attached != Some(true)
            && !state.inventory.trade.open
            && !self.fishing.waiting_for_bobber()
            && wow_policy::combat::engagement::attackers(snapshot).is_empty()
            && !(self.observed_group_mission()
                && wow_policy::group::encounter::from_observed(snapshot)
                    .preferred_target
                    .is_some())
    }

    fn player_combat_flag(&self) -> bool {
        let state = &self.state.authoritative;
        state
            .session
            .character_guid
            .map(EntityId)
            .is_some_and(|player| {
                state
                    .entities
                    .0
                    .get(&player)
                    .and_then(|entity| entity.in_combat())
                    == Some(true)
            })
    }

    pub(super) fn own_active_cast(&self, wall_ms: u64) -> bool {
        let state = &self.state.authoritative;
        state
            .session
            .character_guid
            .map(EntityId)
            .is_some_and(|player| state.active_cast_at(player, wall_ms).is_some())
    }

    /// Only new voluntary work can yield to a settling corpse cast. An active
    /// loot/quest/maintenance transaction retains its existing precedence.
    fn voluntary_corpse_opportunity(&self, snapshot: &Snapshot, now: Instant) -> bool {
        let terminal_combat = self.pending_quest_action.as_ref().is_none_or(|pending| {
            matches!(pending,PendingQuestAction::Combat{target,..}
                if snapshot.state.entities.0.get(target).is_none_or(|entity|entity.is_dead()))
        });
        self.state.runnable()
            && self.state.activation==ActivationStage::Act
            && snapshot.state.session.in_world
            && self.player_life_status()==PlayerLifeStatus::Alive
            && !snapshot.state.desync.suspect
            && !self.world_transfer_held
            && snapshot.state.group.lifecycle==wow_state::group::GroupLifecycle::Solo
            && matches!(self.state.mission.intent,MissionIntent::Quest|MissionIntent::Goal{..})
            && self.state.mission.permissions.contains(PermissionSet::LOOT)
            && !self.corpse_storage_blocked()
            && self.global_corpse_safety_allowed(snapshot)
            && (self.pending_movement.is_none() || self.loot_preemptible_voluntary_route(snapshot).is_some())
            // A dead/missing combat target is terminal on the next mission tick.
            && terminal_combat
            && self.pending_accept.is_none()
            && self.pending_turn_in.is_none()
            && self.pending_giver_interaction.is_none()
            && self.pending_quest_transport.is_none()
            && self.pending_dismount.is_none()
            && self.loot_lifecycle.movement_handoff.is_none()
            && !self.loot_lifecycle.blocks_open(&snapshot.state.inventory)
            && !self.physical_loot_blocks_new()
            && self.pending_en_route_giver.is_none()
            && self.pending_en_route_grind.is_none()
            && self.pending_en_route_vendor.is_none()
            && self.empty_quest_hub_pull_handoff.is_none()
            && self.maintenance_transactions_idle(now)
    }

    /// Hold only a new pull. The combat flag can outlive the last attacker.
    /// Continue to service survival, inventory and other independent work.
    pub(super) fn corpse_precedes_pull(
        &self,
        snapshot: &Snapshot,
        command: &GameplayCommand,
    ) -> bool {
        if self.post_combat_loot.is_empty() {
            return false;
        }
        let target = match command {
            GameplayCommand::PetAttack { target, .. } => *target,
            _ => {
                let Some(profile) = crate::action::spatial::profile(command) else {
                    return false;
                };
                if !voluntary_offensive_targets(command, profile.target) {
                    return false;
                }
                profile.target
            }
        };
        if wow_policy::combat::engagement::is_attacking_player_or_group(snapshot, target)
            || !self.state.mission.permissions.contains(PermissionSet::LOOT)
            || self.corpse_storage_blocked()
            || !self.global_corpse_safety_allowed(snapshot)
        {
            return false;
        }
        let now = Instant::now();
        self.post_combat_loot.iter().any(|queued| {
            queued.credited_at.is_some()
                && (self.pending_loot_unresolved(
                    queued.target,
                    snapshot.state.inventory.bot_loot_generation,
                ) || (self.queued_corpse_ready(queued, now)
                    && snapshot
                        .state
                        .entities
                        .0
                        .get(&queued.target)
                        .or(queued.cached.as_ref())
                        .is_some_and(|entity| entity.position.is_some())))
        })
    }

    fn credited_corpse_settlement(
        &self,
        snapshot: &Snapshot,
        now: Instant,
        wall_ms: u64,
    ) -> Option<(EntityId, &'static str)> {
        if !self.voluntary_corpse_opportunity(snapshot, now)
            || (self.pending_movement.is_some()
                && self.urgent_quest_movement_maintenance_due(snapshot))
        {
            return None;
        }
        // Preserve the original exact cast hold, and allow a newly credited
        // target awaiting death observation only when an actual cast remains active.
        if let Some(target) =
            self.combat_evidence
                .settling_target(&self.state.authoritative, now, wall_ms)
            && self.post_combat_loot.iter().any(|queued| {
                queued.target == target
                    && (self.queued_corpse_ready(queued, now)
                        || (self.credited_observation_wait(queued, now)
                            && (self.own_active_cast(wall_ms)
                                || self.ready_post_combat_corpse(now, None).is_none())))
            })
        {
            return Some((target, "matching_combat_cast"));
        }
        // Missing death/position or a residual combat flag keeps this
        // corpse ineligible but must not park otherwise valid quest work.
        None
    }

    /// The movement clock must not resume an ordinary discovery route just
    /// before the mission clock can select an eligible corpse. It only yields;
    /// the mission clock retains sole ownership of stop/handoff/dispatch.
    pub(super) fn voluntary_route_yields_to_corpse(
        &self,
        snapshot: &Snapshot,
        now: Instant,
    ) -> bool {
        if self.loot_preemptible_voluntary_route(snapshot).is_none()
            || !self.voluntary_corpse_opportunity(snapshot, now)
            || self.urgent_quest_movement_maintenance_due(snapshot)
        {
            return false;
        }
        let wall_ms = Millis::wall_clock_now().0;
        if self
            .credited_corpse_settlement(snapshot, now, wall_ms)
            .is_some()
        {
            return true;
        }
        !self.player_combat_flag()
            && !self.own_active_cast(wall_ms)
            && self.ready_post_combat_corpse(now, None).is_some()
    }

    /// Shared post-combat scheduler. Mission-specific collection work uses the same
    /// arrival, dispatch, and server-confirmation paths as these ordinary corpses.
    pub(super) async fn tick_global_corpse_loot(&mut self) -> Option<bool> {
        self.refresh_owned_stop();
        if self.pending_owned_stop.is_some() {
            return None;
        }
        self.release_terminal_pending_combat();
        if self.loot_lifecycle.movement_handoff.is_some_and(|handoff| {
            !handoff.handoff.context_matches(&self.state)
                || !self
                    .post_combat_loot
                    .iter()
                    .any(|queued| queued.target == handoff.target)
        }) {
            self.loot_lifecycle.movement_handoff = None;
        }
        if !self.state.mission.permissions.contains(PermissionSet::LOOT) {
            self.loot_lifecycle.movement_handoff = None;
            self.post_combat_loot.clear();
            return None;
        }
        if self.post_combat_loot.is_empty()
            && !matches!(
                self.pending_quest_action,
                Some(
                    PendingQuestAction::CorpseLoot { .. }
                        | PendingQuestAction::CorpseLootDelay { .. }
                        | PendingQuestAction::Loot { .. }
                )
            )
        {
            return None;
        }
        let state = &self.state.authoritative;
        let snapshot = Snapshot::from_state(state);
        if !self.global_corpse_safety_allowed(&snapshot) {
            return None;
        }
        if self.pending_movement.is_some()
            && self.loot_preemptible_voluntary_route(&snapshot).is_none()
        {
            return None;
        }
        let now = Instant::now();
        let wall_ms = Millis::wall_clock_now().0;
        if let Some((target, reason)) = self.credited_corpse_settlement(&snapshot, now, wall_ms) {
            let message = format!("corpse {target} awaiting cast evidence: {reason}");
            if self.last_wait_reason.as_deref() != Some(message.as_str()) {
                self.diagnostic(
                    DiagnosticStream::Transition,
                    "post_combat_corpse_settlement",
                    serde_json::json!({"target":target,"reason":reason}),
                );
            }
            self.waiting(message);
            return None;
        }
        // Preserve the hard combat flag and generic no-loot cast rule. A
        // settlement wait never authorizes loot or advances its handoff.
        if self.player_combat_flag() || self.own_active_cast(wall_ms) {
            return None;
        }
        // New Hub/Field preemption is voluntary and cannot interrupt an
        // existing transaction or urgent movement maintenance.
        if self.pending_movement.as_ref().is_some_and(|route| {
            matches!(
                route.purpose,
                MovementPurpose::EmptyQuestHub | MovementPurpose::EmptyQuestField(_)
            )
        }) && (!self.voluntary_corpse_opportunity(&snapshot, now)
            || self.urgent_quest_movement_maintenance_due(&snapshot))
        {
            return None;
        }
        if self.physical_loot_blocks_new() {
            self.loot_lifecycle.movement_handoff = None;
        }
        // A queued physical stop is not a stationary server pose. Preserve its
        // exact evidence fence but let alternate, nonconflicting tasks run.
        if let Some(handoff) = self.loot_lifecycle.movement_handoff {
            if self.handoff_stationary(handoff.handoff, &state.position) {
                self.loot_lifecycle.movement_handoff = None;
            } else {
                self.waiting(format!(
                    "corpse {} deferred until stationary pose evidence",
                    handoff.target
                ));
                return None;
            }
        }
        if matches!(
            self.pending_quest_action,
            Some(
                PendingQuestAction::CorpseLoot { .. }
                    | PendingQuestAction::CorpseLootDelay { .. }
                    | PendingQuestAction::Loot { .. }
            )
        ) && self.pending_quest_action_blocks()
        {
            return None;
        }
        if self.physical_loot_blocks_new()
            || self.pending_quest_action.is_some()
            || self.pending_accept.is_some()
            || self.pending_turn_in.is_some()
            || self.pending_giver_interaction.is_some()
            || self
                .loot_lifecycle
                .blocks_open(&self.state.authoritative.inventory)
        {
            return None;
        }
        // Keep each corpse independent: only real stale evidence removes it.
        let now = Instant::now();
        let stale = self
            .post_combat_loot
            .iter()
            .filter_map(|queued| {
                self.queued_corpse_staleness(queued, now)
                    .map(|reason| (queued.target, reason))
            })
            .collect::<Vec<_>>();
        for (target, reason) in stale {
            self.diagnostic(
                DiagnosticStream::Transition,
                "post_combat_corpse_retired",
                serde_json::json!({"target":target,"reason":reason}),
            );
            self.remove_queued_corpse(target);
        }
        if self.corpse_storage_blocked() {
            return None;
        }
        let Some(target) = self.ready_post_combat_corpse(now, None) else {
            let target = self.post_combat_loot.front()?.target;
            self.waiting(format!("post-combat corpse {target} is deferred pending death or changed loot eligibility evidence"));
            return None;
        };
        if self.pending_movement.is_some() {
            // The same selection above proves this corpse is eligible now.
            // Stop only the authorized ordinary search; the next mission tick
            // rechecks all combat, inventory, ownership, and spatial gates.
            tracing::info!(lane=?self.state.lane, ?target,
                "eligible post-combat corpse preempted ordinary quest search");
            let handoff = self
                .stop_active_movement_for_handoff("eligible post-combat corpse")
                .await;
            if !handoff.driver_alive() {
                return Some(false);
            }
            if let Some(stop) = &self.pending_owned_stop {
                self.pending_corpse_stop_arrival = Some((target, stop.handoff));
            }
            self.loot_lifecycle.movement_handoff = Some(CorpseMovementHandoff { target, handoff });
            return Some(true);
        }
        let baseline_generation = self.state.authoritative.inventory.bot_loot_generation;
        tracing::info!(lane=?self.state.lane, ?target, baseline_generation, "global post-combat corpse loot selected before next mission target");
        self.last_dispatch = DispatchOutcome::Rejected;
        let running = self
            .dispatch_quest_semantic(
                GameplayCommand::Loot(target),
                PendingQuestAction::CorpseLoot {
                    target,
                    baseline_generation,
                    started: now,
                },
            )
            .await;
        // An unsuccessful admission did not consume a gameplay action.
        (!running || self.last_dispatch != DispatchOutcome::Rejected).then_some(running)
    }

    fn loot_deferral_evidence(&self, target: EntityId) -> LootDeferralEvidence {
        let state = &self.state.authoritative;
        let entity = state.entities.0.get(&target);
        LootDeferralEvidence {
            character: state.session.character_guid,
            target_position: entity.and_then(|entity| entity.position),
            target_health: entity.and_then(|entity| entity.health),
            target_ready: entity.map(|entity| (entity.interactable, entity.resource_node_ready)),
            player_position: self.active_mover_position(),
            free_slots: state
                .inventory
                .free_slots_authoritative
                .then_some(state.inventory.free_slots),
        }
    }

    pub(super) fn loot_target_deferred(&self, target: EntityId) -> bool {
        let Some(deferral) = self.loot_retry_after.get(&target) else {
            return false;
        };
        // An explicitly failed exact corpse release can authorize a DIFFERENT
        // spatial approach, not an equivalent loot request from the same pose.
        if !deferral.full_bag && self.tight_corpse_retry_range(target).is_some() {
            return false;
        }
        deferral.blocks(self.loot_deferral_evidence(target))
    }

    pub(super) fn defer_full_bag_loot(&mut self, target: EntityId) {
        self.loot_retry_after.insert(
            target,
            LootDeferral {
                attempts: u8::MAX,
                full_bag: true,
                evidence: self.loot_deferral_evidence(target),
            },
        );
    }

    pub(super) fn defer_unconfirmed_bot_loot(&mut self, target: EntityId) {
        if self.bag_full_loot_targets.contains(&target) {
            return;
        }
        let evidence = self.loot_deferral_evidence(target);
        let attempts = self.loot_retry_after.get(&target).map_or(1, |previous| {
            if previous.blocks(evidence) {
                previous.attempts.saturating_add(1)
            } else {
                1
            }
        });
        let _ = self.observe_progress(ProgressActivity::Loot, target, ProgressOutcome::Unconfirmed);
        self.loot_retry_after.insert(
            target,
            LootDeferral {
                attempts,
                full_bag: false,
                evidence,
            },
        );
        self.diagnostic(DiagnosticStream::Transition, "progress_recovery",
            serde_json::json!({"activity":"loot","entity":target,"action":"defer_loot_until_changed_evidence","attempts":attempts}));
    }

    pub(super) fn chest_target_deferred(&self, target: EntityId) -> bool {
        self.chest_loot_retry_after
            .get(&target)
            .is_some_and(|deferral| deferral.blocks(self.loot_deferral_evidence(target)))
    }

    pub(super) fn defer_chest_loot(&mut self, target: EntityId) {
        self.chest_loot_retry_after.insert(
            target,
            LootDeferral {
                attempts: 1,
                full_bag: false,
                evidence: self.loot_deferral_evidence(target),
            },
        );
    }

    /// Clear only the local physical projection on a newer proxy snapshot
    /// that proves the exact old lease cannot remain. This is not a semantic
    /// close, inventory gain, or quest progress observation.
    pub(super) fn reconcile_bot_loot(&mut self) {
        let Some(window) = self.loot_lifecycle.typed_window else {
            return;
        };
        if window.physical_cleared
            || !self.physical_loot_snapshot.is_some_and(|physical| {
                physical.revision > window.physical_revision
                    && (physical.writer > window.key.writer
                        || (physical.writer == window.key.writer && physical.lease.is_none()))
            })
        {
            return;
        }
        let inventory = &mut self.state.authoritative.inventory;
        if inventory.current_loot == Some(window.key.target)
            && inventory.current_loot_owner == Some(LootOwnership::Bot)
            && inventory.bot_loot_generation == window.generation
        {
            inventory.current_loot = None;
            inventory.current_loot_owner = None;
        }
        self.loot_lifecycle.open = None;
        self.loot_lifecycle.uncertain = None;
        if let Some(window) = self.loot_lifecycle.typed_window.as_mut() {
            window.physical_cleared = true;
        }
        self.loot_lifecycle.completed = None;
        self.diagnostic(DiagnosticStream::Transition, "loot_physical_clear_without_semantic_close",
            serde_json::json!({"action_id":window.key.action.get(),"target":window.key.target.get(),"completion_confirmed":false}));
    }

    /// Pending semantic work may defer; an unresolved physical request stays
    /// fenced until its exact terminal result or explicit writer/world retirement.
    pub(super) fn pending_loot_unresolved(&self, target: EntityId, baseline: u64) -> bool {
        if self.pending_loot_awaits_close(target, baseline)
            || self
                .physical_loot_snapshot
                .is_some_and(|physical| physical.lease.is_some_and(|lease| lease.target == target))
        {
            return true;
        }
        self.loot_admission_intents.iter().any(|intent| {
            use wow_control_proto::LootSemanticPhase as P;
            if intent.target != target || !intent.physical_context.matches(&self.state) {
                return false;
            }
            if matches!(
                intent.phase,
                Some(P::RejectedBeforeWrite | P::InitialRejected { .. } | P::Closed { .. })
            ) {
                return false;
            }
            // Physical clearance permits other targets, not an equivalent
            // retry. Actual writer retirement is a terminal physical edge.
            !self.local_loot_writer_retired(intent)
        })
    }
}

#[cfg(test)]
mod fixtures {
    use super::*;

    #[test]
    fn interrupted_collection_and_local_abandonment_cannot_complete_bot_loot() {
        let now = Instant::now();
        let target = EntityId(2);
        for server_confirmed in [false, true] {
            let mut lifecycle = LootLifecycle::default();
            let mut state = wow_state::AuthoritativeState::default();
            let open = ProtocolObservation::LootOpened {
                target,
                ownership: LootOwnership::Bot,
            };
            lifecycle.observe(&state.inventory, &open, now);
            reduce(&mut state, open);
            let baseline = state.inventory.bot_loot_generation;
            let interrupted = ProtocolObservation::LootInterrupted {
                target,
                server_confirmed,
            };
            lifecycle.observe(&state.inventory, &interrupted, now);
            reduce(&mut state, interrupted);
            assert!(!lifecycle.completed(target, 0));
            assert_eq!(lifecycle.blocks_open(&state.inventory), !server_confirmed);
            assert_eq!(
                state.inventory.bot_loot_generation,
                baseline + u64::from(server_confirmed)
            );
            // A late bot release cannot clear or confirm human-owned loot.
            let manual = ProtocolObservation::LootOpened {
                target,
                ownership: LootOwnership::Player,
            };
            lifecycle.observe(&state.inventory, &manual, now);
            reduce(&mut state, manual);
            let late = ProtocolObservation::LootInterrupted {
                target,
                server_confirmed: true,
            };
            lifecycle.observe(&state.inventory, &late, now);
            reduce(&mut state, late);
            assert_eq!(
                state.inventory.current_loot_owner,
                Some(LootOwnership::Player)
            );
            assert!(!lifecycle.completed(target, 0));
        }
    }

    #[test]
    fn repeated_bot_open_keeps_exact_generation_until_matching_close() {
        let now = Instant::now();
        let target = EntityId(1);
        let mut lifecycle = LootLifecycle::default();
        let mut state = wow_state::AuthoritativeState::default();
        let open = ProtocolObservation::LootOpened {
            target,
            ownership: LootOwnership::Bot,
        };
        for at in [now, now + Duration::from_secs(60)] {
            lifecycle.observe(&state.inventory, &open, at);
            reduce(&mut state, open.clone());
        }
        assert!(lifecycle.awaits_close(target, 1));
        assert!(lifecycle.blocks_open(&state.inventory));
        assert!(!lifecycle.completed(target, 1));
        let close = ProtocolObservation::LootClosed {
            ownership: LootOwnership::Bot,
        };
        lifecycle.observe(&state.inventory, &close, now + Duration::from_secs(120));
        reduce(&mut state, close);
        assert!(lifecycle.completed(target, 1));
        assert!(!lifecycle.blocks_open(&state.inventory));
    }

    #[test]
    fn unconfirmed_window_preserves_inventory_and_physical_fence() {
        let now = Instant::now();
        let mut lifecycle = LootLifecycle::default();
        let mut world = wow_state::AuthoritativeState::default();
        let target = EntityId(1);
        let open = ProtocolObservation::LootOpened {
            target,
            ownership: LootOwnership::Bot,
        };
        lifecycle.observe(&world.inventory, &open, now);
        reduce(&mut world, open);
        world.inventory.items.insert(7, 3);
        assert_eq!(world.inventory.current_loot, Some(target));
        assert_eq!(world.inventory.count(7), 3);
        assert!(lifecycle.blocks_open(&world.inventory));
        assert!(!lifecycle.completed(target, 0));
    }
}

#[cfg(test)]
mod movement_handoff_tests {
    use super::*;

    #[test]
    fn direct_loot_admission_fences_before_binding_and_reopens_only_on_physical_evidence() {
        use super::super::tests::test_engine;
        use wow_control_proto::{
            LootAdmissionKey, LootQueueBinding, LootSemanticPhase as P, PhysicalLootKind,
        };
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.position.player = Some(WorldPosition::default());
        let (mut engine, _) = test_engine(Mission::quest(MissionId(1)), state);
        let stamp = engine.state.stamp();
        let target = EntityId(77);
        let action = SendableAction::from_validated(ValidatedAction {
            id: ActionId(99),
            task: TaskId(1),
            origin: PlanOrigin::SystemPolicy,
            stamp,
            command: GameplayCommand::Loot(target),
        });
        // Simulate the exact local Sent boundary; this test exercises
        // admission receipts independently of the transport validator.
        engine.record_local_loot_sent(engine.capture_local_loot_intent(&action));
        assert!(engine.local_loot_receipt_pending());
        let mut physical = engine.physical_loot_snapshot.unwrap();
        physical.writer = 2;
        physical.revision = 2;
        engine.observe_physical_loot(physical);
        assert!(
            engine.local_loot_receipt_pending(),
            "unbound intent may still be admitted by the new writer"
        );
        let key = LootAdmissionKey {
            account: wow_domain::AccountId(1),
            lane: engine.state.lane,
            worker: engine.state.worker,
            writer: 2,
            world: 1,
            owner: stamp.ownership,
            epoch: stamp.movement,
            action: action.id(),
            sequence: 1,
            target,
            kind: PhysicalLootKind::Direct,
        };
        engine.bind_loot_queue(LootQueueBinding {
            key,
            submitted_stamp: stamp,
        });
        assert!(engine.local_loot_receipt_pending());
        engine.observe_exact_loot_semantic(wow_control_proto::LootSemanticEvent {
            key,
            phase: P::PrimaryWritten {
                physical_revision: 3,
            },
        });
        assert!(engine.local_loot_receipt_pending());
        engine.observe_exact_loot_semantic(wow_control_proto::LootSemanticEvent {
            key,
            phase: P::AuthorityRevoked,
        });
        assert!(
            engine.local_loot_receipt_pending(),
            "authority revocation is not a close"
        );
        physical.revision = 3;
        engine.observe_physical_loot(physical);
        assert!(
            engine.local_loot_receipt_pending(),
            "same revision cannot prove clearance"
        );
        physical.revision = 4;
        engine.observe_physical_loot(physical);
        assert!(
            !engine.local_loot_receipt_pending(),
            "other targets may use a newer clear writer snapshot"
        );
        assert!(
            engine.pending_loot_unresolved(target, 0),
            "same unresolved loot must not reissue"
        );
        assert!(!engine.pending_loot_unresolved(EntityId(78), 0));
        assert!(!engine.pending_loot_completed(target, 0));
        physical.writer = 3;
        physical.revision = 5;
        engine.observe_physical_loot(physical);
        assert!(
            !engine.pending_loot_unresolved(target, 0),
            "actual writer retirement closes the physical fence"
        );
        assert!(!engine.pending_loot_completed(target, 0));
    }

    #[tokio::test]
    async fn unresolved_shared_stop_defers_ready_corpse_without_consuming_scheduler() {
        use super::super::tests::test_engine;
        use wow_state::entities::{EntityKind, EntityState};
        let player = EntityId(1);
        let target = EntityId(77);
        let origin = WorldPosition {
            map: 1,
            ..Default::default()
        };
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.position.player = Some(origin);
        state.position.provenance = MovementProvenance::Server;
        state.position.client_time = 12;
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                position: Some(origin),
                health: Some((100, 100)),
                unit_flags: Some(0),
                mount_display_id: Some(0),
                ..Default::default()
            },
        );
        let corpse = EntityState {
            id: target,
            kind: EntityKind::Unit,
            position: Some(origin),
            health: Some((0, 100)),
            ..Default::default()
        };
        state.entities.0.insert(target, corpse.clone());
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), state);
        assert!(engine.queue_post_combat_corpse(
            target,
            Some(corpse),
            CorpseAdmission::ObservedDeath
        ));
        assert_eq!(
            engine.ready_post_combat_corpse(Instant::now(), None),
            Some(target)
        );
        let handoff = MovementHandoff::capture(&engine.state, true);
        engine.arm_owned_stop(handoff, PlanOrigin::SystemPolicy);
        let stop = engine
            .pending_owned_stop
            .as_mut()
            .expect("physical stop must be armed");
        stop.action = Some(ActionId(99));
        stop.actor_accepted = true;
        for _ in 0..3 {
            assert_eq!(engine.tick_global_corpse_loot().await, None);
            assert!(
                engine
                    .post_combat_loot
                    .iter()
                    .any(|queued| queued.target == target)
            );
            assert_eq!(
                engine.pending_owned_stop.as_ref().unwrap().action,
                Some(ActionId(99))
            );
            assert!(proxy.try_recv().is_err());
        }
        // Even a new server pose cannot prove the queued stop has been
        // written. A mismatched receipt cannot release it either.
        engine.state.authoritative.position.client_time = 13;
        engine.refresh_owned_stop();
        assert!(engine.pending_owned_stop.is_some());
        engine.observe_owned_stop_written(ActionId(98), player, 0, 13);
        engine.refresh_owned_stop();
        assert!(engine.pending_owned_stop.is_some());
        // The exact write followed by a newer server pose settles the
        // obligation without claiming any corpse collection.
        engine.observe_owned_stop_written(ActionId(99), player, 0, 13);
        engine.state.authoritative.position.client_time = 14;
        engine.refresh_owned_stop();
        assert!(engine.pending_owned_stop.is_none());
        assert_eq!(
            engine.ready_post_combat_corpse(Instant::now(), None),
            Some(target)
        );
        assert!(!engine.looted_corpses.contains(&target));
    }

    #[test]
    fn handoff_requires_stationary_evidence_and_does_not_equate_queue_with_server_stop() {
        let mut position = wow_state::position::PositionState {
            moving: true,
            player: Some(WorldPosition::default()),
            client_time: 12,
            provenance: MovementProvenance::BotPrediction,
            ..Default::default()
        };
        let mut handoff = MovementHandoff {
            disposition: MovementStopDisposition::StopQueued,
            stamp: ValidityStamp {
                state: StateRevision::ZERO,
                mission: MissionRevision::ZERO,
                permission: PermissionRevision::ZERO,
                worker: WorkerGeneration(1),
                ownership: OwnershipGeneration::ZERO,
                movement: MovementEpoch::ZERO,
            },
            client_time: 12,
            map: Some(0),
            character: Some(1),
            controlled_mover: None,
            initial_provenance: MovementProvenance::BotPrediction,
            initially_moving: true,
            awaiting_step: true,
            started: Instant::now(),
        };
        assert!(handoff.authority_matches(handoff.stamp));
        let changed_owner = ValidityStamp {
            ownership: handoff.stamp.ownership.next(),
            ..handoff.stamp
        };
        assert!(!handoff.authority_matches(changed_owner));
        assert!(!handoff.operationally_stationary(&position));
        position.moving = false;
        assert!(!handoff.operationally_stationary(&position));
        position.client_time = 13;
        assert!(handoff.operationally_stationary(&position));
        handoff.disposition = MovementStopDisposition::StopRejected;
        assert!(!handoff.operationally_stationary(&position));
        position.provenance = MovementProvenance::Server;
        assert!(handoff.operationally_stationary(&position));
    }
}
