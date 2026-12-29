//! Local confirmation and recovery for bot-owned loot. A timeout is not a
//! server close, and cannot confirm a collection or close a player's window.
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

const CORPSE_OBSERVATION_GRACE: Duration = Duration::from_secs(2);

const CORPSE_QUEUE_CAPACITY: usize = 32;
const CORPSE_QUEUE_LIFETIME: Duration = Duration::from_secs(60);

const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
const LOOT_HANDOFF_WAIT: Duration = Duration::from_secs(3);
const LOOT_HANDOFF_RETRY: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
struct CorpseMovementHandoff {
    target: EntityId,
    deadline: Instant,
    handoff: MovementHandoff,
}

// Stock UNIT_FLAG_LOOTING represents the visible corpse-loot pose. It is
// not a window identity, inventory receipt, or close acknowledgement.
const CORPSE_LOOTING_POSE: u32 = 0x0000_0400;

#[derive(Clone, Copy, Debug)]
struct TypedLootWindow {
    key: wow_control_proto::LootAdmissionKey,
    generation: u64,
    physical_revision: u64,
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
    open: Option<(EntityId, u64, Instant)>,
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
        now: Instant,
        key: Option<wow_control_proto::LootAdmissionKey>,
    ) {
        match observation {
            ProtocolObservation::LootOpened {
                target,
                ownership: LootOwnership::Bot,
            } => {
                // The reducer advances the generation on every open observation.
                // Keep a repeat of the same current window matched to that next
                // generation, but never let repeat observations restart its wait.
                let deadline = self
                    .open
                    .filter(|(existing, generation, _)| {
                        existing == target
                            && inventory.current_loot == Some(*target)
                            && inventory.current_loot_owner == Some(LootOwnership::Bot)
                            && inventory.bot_loot_generation == *generation
                    })
                    .map_or(now + CLOSE_TIMEOUT, |(_, _, deadline)| deadline);
                self.open = Some((
                    *target,
                    inventory.bot_loot_generation.wrapping_add(1),
                    deadline,
                ));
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
                if let Some((target, generation, _)) = self.open.take()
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
            ProtocolObservation::LootInterrupted { target, .. } => {
                if self.open.is_some_and(|(id, _, _)| id == *target)
                    && inventory.current_loot == Some(*target)
                    && inventory.current_loot_owner == Some(LootOwnership::Bot)
                {
                    self.open = None;
                    self.completed = None;
                }
                if self.uncertain == Some(*target) {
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
                if self.open.is_some_and(|(target, _, _)| target == *entity) {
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
            .is_some_and(|(id, generation, _)| id == target && generation > baseline)
    }

    pub(super) fn closure_uncertain(&self) -> bool {
        self.uncertain.is_some()
    }

    pub(super) fn blocks_open(&self, inventory: &wow_state::inventory::InventoryState) -> bool {
        self.closure_uncertain() || inventory.current_loot.is_some()
    }

    fn expire(
        &mut self,
        inventory: &mut wow_state::inventory::InventoryState,
        now: Instant,
    ) -> Option<EntityId> {
        let (target, generation, deadline) = self.open?;
        if now < deadline {
            return None;
        }
        self.open = None;
        if inventory.current_loot != Some(target)
            || inventory.current_loot_owner != Some(LootOwnership::Bot)
            || inventory.bot_loot_generation != generation
        {
            return None;
        }
        inventory.current_loot = None;
        inventory.current_loot_owner = None;
        self.uncertain = Some(target);
        Some(target)
    }
}

const LOOT_LOCAL_INTENT_CAP: usize = 32;
const LOOT_LOCAL_INTENT_TTL: Duration = Duration::from_secs(30);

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
    started: Instant,
    kind: QuestLootPendingKind,
}
impl QuestLootOwner {
    fn from_pending(pending: &PendingQuestAction) -> Option<Self> {
        use QuestLootPendingKind as K;
        let (target, started, kind) = match pending {
            PendingQuestAction::CorpseLoot {
                target, started, ..
            } => (*target, *started, K::Corpse),
            PendingQuestAction::Loot {
                target, started, ..
            } => (*target, *started, K::Item),
            PendingQuestAction::QuestObjectUse {
                target, started, ..
            } => (*target, *started, K::QuestObject),
            PendingQuestAction::ControlActivation { target, started } => {
                (*target, *started, K::Control)
            }
            PendingQuestAction::Interact { target, started } => (*target, *started, K::Interact),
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
    pub(super) binding: Option<wow_control_proto::LootAdmissionKey>,
    phase: Option<wow_control_proto::LootSemanticPhase>,
    quest_owner: Option<QuestLootOwner>,
}

impl LocalLootIntent {
    fn context_matches(&self, state: &LaneState, now: Instant) -> bool {
        let stamp = state.stamp();
        now.saturating_duration_since(self.sent_at) < LOOT_LOCAL_INTENT_TTL
            && self.stamp.worker == stamp.worker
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
            binding: None,
            phase: None,
            quest_owner: None,
        })
    }

    fn prune_local_loot_intents(&mut self, now: Instant) {
        let state = &self.state;
        self.loot_admission_intents
            .retain(|intent| intent.context_matches(state, now));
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
            self.loot_admission_intents.pop_front();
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

    pub(super) fn exact_pending_quest_loot_matches(
        &self,
        key: wow_control_proto::LootAdmissionKey,
    ) -> bool {
        let owner = self
            .loot_admission_intents
            .iter()
            .find(|intent| {
                intent.binding == Some(key)
                    && Some(intent.action) == self.latest_loot_semantic_action
                    && intent.context_matches(&self.state, Instant::now())
            })
            .and_then(|intent| intent.quest_owner);
        owner.is_some_and(|owner| {
            self.pending_quest_action
                .as_ref()
                .and_then(QuestLootOwner::from_pending)
                == Some(owner)
        })
    }

    fn pending_accepts_loot_key(&self, key: wow_control_proto::LootAdmissionKey) -> bool {
        if !self.exact_pending_quest_loot_matches(key) {
            return false;
        }
        match key.kind {
            wow_control_proto::PhysicalLootKind::Direct => matches!(
                self.pending_quest_action,
                Some(PendingQuestAction::CorpseLoot { .. } | PendingQuestAction::Loot { .. })
            ),
            wow_control_proto::PhysicalLootKind::QuestObject => matches!(
                self.pending_quest_action,
                Some(PendingQuestAction::CorpseLoot { .. })
            ),
            _ => false,
        }
    }

    pub(super) fn pending_loot_completed(&self, target: EntityId, baseline: u64) -> bool {
        self.loot_lifecycle.completed.is_some_and(|witness| {
            witness.target == target
                && witness.generation > baseline
                && witness
                    .key
                    .is_none_or(|key| self.pending_accepts_loot_key(key))
        })
    }

    pub(super) fn pending_loot_awaits_close(&self, target: EntityId, baseline: u64) -> bool {
        self.loot_lifecycle.open.is_some_and(|(id, generation, _)| {
            id == target
                && generation > baseline
                && self.loot_lifecycle.typed_window.is_none_or(|window| {
                    window.generation == generation && self.pending_accepts_loot_key(window.key)
                })
        })
    }

    pub(super) fn pending_loot_superseded(&self, target: EntityId, baseline: u64) -> bool {
        // A newer actual local Sent on this target supersedes the exact old
        // pending owner's retry authority, even if the newer window's close
        // event is lost or its transient witness is replaced. This is not
        // evidence that either action reached the realm or completed.
        let now = Instant::now();
        let same_target_newer_sent = self
            .pending_quest_action
            .as_ref()
            .and_then(QuestLootOwner::from_pending)
            .filter(|owner| owner.target == target)
            .and_then(|owner| {
                self.loot_admission_intents.iter().position(|intent| {
                    intent.quest_owner == Some(owner)
                        && intent.target == target
                        && intent.context_matches(&self.state, now)
                })
            })
            .is_some_and(|old_index| {
                self.loot_admission_intents
                    .iter()
                    .skip(old_index + 1)
                    .any(|intent| {
                        intent.target == target && intent.context_matches(&self.state, now)
                    })
            });
        same_target_newer_sent
            || self.loot_lifecycle.typed_window.is_some_and(|window| {
                window.key.target == target
                    && window.generation > baseline
                    && !self.pending_accepts_loot_key(window.key)
            })
            || self.loot_lifecycle.completed.is_some_and(|witness| {
                witness.target == target
                    && witness.generation > baseline
                    && witness
                        .key
                        .is_some_and(|key| !self.pending_accepts_loot_key(key))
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
                    && request.authority_matches(&self.state)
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
        if Some(key.action) != self.latest_loot_semantic_action
            || !self.physical_loot_snapshot.is_some_and(|physical| {
                physical.active
                    && physical.account == key.account
                    && physical.lane == key.lane
                    && physical.worker == key.worker
                    && physical.writer == key.writer
            })
        {
            return None;
        }
        let index = self
            .loot_admission_intents
            .iter()
            .position(|intent| intent.binding == Some(key))?;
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
                self.loot_lifecycle.typed_window = Some(TypedLootWindow {
                    key,
                    generation: inventory.bot_loot_generation.wrapping_add(1),
                    physical_revision,
                });
            }
            P::Closed { .. } => {
                let inventory = &self.state.authoritative.inventory;
                if !self.loot_lifecycle.typed_window.is_some_and(|window| {
                    window.key == key
                        && inventory.current_loot == Some(key.target)
                        && inventory.current_loot_owner == Some(LootOwnership::Bot)
                        && inventory.bot_loot_generation == window.generation
                        && self
                            .loot_lifecycle
                            .open
                            .is_some_and(|(target, generation, _)| {
                                target == key.target && generation == window.generation
                            })
                }) {
                    return None;
                }
                self.loot_lifecycle.typed_window = None;
            }
            _ => {}
        }
        self.loot_admission_intents[index].phase = Some(event.phase);
        match event.phase {
            P::PrimaryWritten { .. } | P::PrimaryUnknown | P::AuthorityRevoked => None,
            P::RejectedBeforeWrite => {
                if self.exact_pending_quest_loot_matches(key) {
                    self.pending_quest_action = None;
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
                // skin/fishing. Existing actual evidence or timeout settles it.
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
        });
    }

    pub(super) fn loot_request_transport_result(&mut self, action: ActionId, accepted: bool) {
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
        if !request.authority_matches(&self.state)
            || inventory.current_loot.is_some()
            || inventory.loot_generation != request.loot_generation
            || inventory.bot_loot_generation != request.bot_generation
        {
            return false;
        }
        if request.system_policy
            && !matches!(self.pending_quest_action, Some(PendingQuestAction::CorpseLoot { target: pending, .. } | PendingQuestAction::Loot { target: pending, .. }) if pending == target)
        {
            return false;
        }
        if request.system_policy
            && request.approach.is_some()
            && matches!(self.pending_quest_action, Some(PendingQuestAction::CorpseLoot { target: pending, baseline_generation, .. }) if pending == target && baseline_generation == request.bot_generation)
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
        if self.post_combat_loot.len() < CORPSE_QUEUE_CAPACITY {
            self.post_combat_loot
                .push_back(QueuedCorpse::new(target, now, corpse, admission));
            true
        } else {
            false
        }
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
        {
            return;
        }
        self.watch_progress(ProgressActivity::Loot, target, ProgressOutcome::Confirmed);
        self.looted_corpses.insert(target);
        self.remove_queued_corpse(target);
    }

    fn queued_corpse_staleness(&self, queued: &QueuedCorpse, now: Instant) -> Option<&'static str> {
        let target = queued.target;
        let observed = self.state.authoritative.entities.0.get(&target);
        let dead = observed.is_some_and(|entity| entity.is_dead());
        let age = now.saturating_duration_since(queued.queued_at);
        if age >= CORPSE_QUEUE_LIFETIME {
            Some("queue_expired")
        } else if self.looted_corpses.contains(&target) {
            Some("already_looted")
        } else if !self.bag_full_loot_targets.contains(&target)
            && self
                .loot_retry_after
                .get(&target)
                .is_some_and(|(_, retry)| retry.is_none())
        {
            Some("retry_exhausted")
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
        } else if !dead
            && age >= CORPSE_OBSERVATION_GRACE
            && !queued
                .cached
                .as_ref()
                .is_some_and(|entity| entity.is_dead())
        {
            Some("death_evidence_expired")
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
            && !self
                .loot_retry_after
                .get(&queued.target)
                .is_some_and(|(_, retry)| retry.is_some_and(|deadline| deadline > now))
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
                || now.saturating_duration_since(queued.queued_at) >= CORPSE_OBSERVATION_GRACE
                    && queued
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
            && now.saturating_duration_since(queued.queued_at) < CORPSE_OBSERVATION_GRACE
            && self.queued_corpse_available(queued, now)
            && !self.queued_corpse_ready(queued, now)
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
                && (self.pending_loot_awaits_close(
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
        // target to await death observation only during its existing grace.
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
        // A residual combat flag is a no-loot gate, not proof of another
        // attacker. Allow a recent credited death one existing response-window
        // bound to settle. Do not extend it on a duplicate credit or new tick.
        if self.player_combat_flag() {
            return self
                .post_combat_loot
                .iter()
                .find(|queued| {
                    queued.credited_at.is_some_and(|credited| {
                        now.saturating_duration_since(credited)
                            < combat_evidence::RECOVERY_CAST_RESPONSE_WAIT
                    }) && (self.queued_corpse_ready(queued, now)
                        || self.credited_observation_wait(queued, now))
                })
                .map(|queued| (queued.target, "residual_combat_flag"));
        }
        // Never delay an already eligible alternative corpse just because a
        // different credited kill is awaiting exact death/position evidence.
        if self.ready_post_combat_corpse(now, None).is_none() {
            return self
                .post_combat_loot
                .iter()
                .find(|queued| self.credited_observation_wait(queued, now))
                .map(|queued| (queued.target, "death_observation_grace"));
        }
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
            let message = format!("corpse {target} awaiting bounded settlement: {reason}");
            if self.last_wait_reason.as_deref() != Some(message.as_str()) {
                self.diagnostic(
                    DiagnosticStream::Transition,
                    "post_combat_corpse_settlement",
                    serde_json::json!({"target":target,"reason":reason}),
                );
            }
            self.waiting(message);
            return Some(true);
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
        // Local movement ownership was released, but a queued stop is not
        // the server's stop acknowledgement. Do not start another approach
        // until the operational pose is stationary, or defer the corpse on
        // a bounded timeout. Predicted stationarity is not treated as server
        // evidence; normal range/loot confirmation still applies afterward.
        if let Some(handoff) = self.loot_lifecycle.movement_handoff {
            let now = Instant::now();
            if self.handoff_stationary(handoff.handoff, &state.position) {
                self.loot_lifecycle.movement_handoff = None;
            } else if now >= handoff.deadline {
                self.loot_lifecycle.movement_handoff = None;
                self.unconfirmed_arrival_targets
                    .insert(handoff.target, now + LOOT_HANDOFF_RETRY);
                self.waiting(format!(
                    "corpse {} deferred: movement stop remains unconfirmed",
                    handoff.target
                ));
                return None;
            } else {
                self.waiting(format!(
                    "corpse {} awaiting a stationary pose after quest-search handoff",
                    handoff.target
                ));
                return Some(true);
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
            return Some(true);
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
            self.waiting(format!("post-combat corpse {target} is waiting for death evidence or an interaction/loot retry delay"));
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
            self.loot_lifecycle.movement_handoff = Some(CorpseMovementHandoff {
                target,
                deadline: Instant::now() + LOOT_HANDOFF_WAIT,
                handoff,
            });
            return Some(true);
        }
        let baseline_generation = self.state.authoritative.inventory.bot_loot_generation;
        tracing::info!(lane=?self.state.lane, ?target, baseline_generation, "global post-combat corpse loot selected before next mission target");
        Some(
            self.dispatch_quest_semantic(
                GameplayCommand::Loot(target),
                PendingQuestAction::CorpseLoot {
                    target,
                    baseline_generation,
                    started: now,
                },
            )
            .await,
        )
    }

    pub(super) fn defer_unconfirmed_bot_loot(&mut self, target: EntityId) {
        if self.bag_full_loot_targets.contains(&target) {
            return;
        }
        let recovery =
            self.observe_progress(ProgressActivity::Loot, target, ProgressOutcome::Unconfirmed);
        let attempts = self
            .loot_retry_after
            .get(&target)
            .map_or(1, |(attempts, _)| attempts.saturating_add(1));
        let delay = if matches!(
            recovery,
            Some(progress_watchdog::Recovery::SuppressLoot { .. })
        ) {
            None
        } else {
            match attempts {
                1 => Some(Duration::from_secs(2)),
                2 => Some(Duration::from_secs(5)),
                3 => Some(Duration::from_secs(10)),
                4 => Some(Duration::from_secs(20)),
                _ => None,
            }
        };
        self.loot_retry_after.insert(
            target,
            (attempts, delay.map(|delay| Instant::now() + delay)),
        );
        self.diagnostic(
            DiagnosticStream::Transition,
            "progress_recovery",
            serde_json::json!({"activity":"loot","entity":target,"action": if delay.is_some() {"defer_loot"} else {"suppress_loot"},"attempts":attempts,"retry_ms":delay.map(|duration|duration.as_millis())}),
        );
    }

    fn release_typed_loot_uncertainty_if_proven(&mut self) {
        if self.loot_lifecycle.open.is_some() {
            return;
        }
        let Some(window) = self.loot_lifecycle.typed_window else {
            return;
        };
        if self.loot_lifecycle.uncertain != Some(window.key.target) {
            return;
        }
        if self.physical_loot_snapshot.is_some_and(|physical| {
            physical.revision > window.physical_revision
                && (physical.writer > window.key.writer
                    || (physical.writer == window.key.writer && physical.lease.is_none()))
        }) {
            self.loot_lifecycle.uncertain = None;
            self.loot_lifecycle.typed_window = None;
            self.diagnostic(DiagnosticStream::Transition,"loot_physical_clear_after_semantic_timeout",serde_json::json!({"action_id":window.key.action.get(),"target":window.key.target.get(),"completion_confirmed":false}));
        }
    }

    pub(super) fn expire_bot_loot(&mut self, now: Instant) {
        self.release_typed_loot_uncertainty_if_proven();
        let Some(target) = self
            .loot_lifecycle
            .expire(&mut self.state.authoritative.inventory, now)
        else {
            return;
        };
        if self
            .loot_lifecycle
            .typed_window
            .is_some_and(|window| window.key.target == target)
        {
            // Missing typed close is uncertainty, not a target-only rejection
            // of a newer action. Existing exact semantic timers own their
            // pending work; only scheduling quarantine may be released.
            self.release_typed_loot_uncertainty_if_proven();
            return;
        }
        if matches!(self.pending_quest_action, Some(PendingQuestAction::Loot { target: id, .. } | PendingQuestAction::CorpseLoot { target: id, .. }) if id == target)
        {
            self.pending_quest_action = None;
        }
        self.remove_queued_corpse(target);
        self.expire_debug_processing_loot(target);
        self.defer_unconfirmed_bot_loot(target);
        let state = &self.state.authoritative;
        let last_observed_corpse_looting_pose = state
            .session
            .character_guid
            .and_then(|player| state.entities.0.get(&EntityId(player)))
            .and_then(|player| player.unit_flags)
            .map(|flags| flags & CORPSE_LOOTING_POSE != 0);
        self.diagnostic(
            DiagnosticStream::Transition,
            "loot_close_timeout",
            serde_json::json!({
                "target": target,
                "server_close_confirmed": false,
                "reopen_blocked": true,
                "last_observed_corpse_looting_pose": last_observed_corpse_looting_pose,
            }),
        );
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
            assert!(!lifecycle.blocks_open(&state.inventory));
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
    fn repeated_bot_open_confirms_only_if_a_matching_close_arrives_before_original_deadline() {
        for close_in_time in [false, true] {
            let now = Instant::now();
            let target = EntityId(1);
            let mut lifecycle = LootLifecycle::default();
            let mut state = wow_state::AuthoritativeState::default();
            let open = ProtocolObservation::LootOpened {
                target,
                ownership: LootOwnership::Bot,
            };
            for opened_at in [now, now + Duration::from_secs(4)] {
                lifecycle.observe(&state.inventory, &open, opened_at);
                reduce(&mut state, open.clone());
            }
            let close = ProtocolObservation::LootClosed {
                ownership: LootOwnership::Bot,
            };
            assert!(
                lifecycle.awaits_close(target, 1),
                "the repeat uses the current generation"
            );
            if close_in_time {
                lifecycle.observe(&state.inventory, &close, now + Duration::from_secs(4));
                reduce(&mut state, close);
                assert!(lifecycle.completed(target, 1));
                assert!(!lifecycle.blocks_open(&state.inventory));
            } else {
                assert_eq!(
                    lifecycle.expire(&mut state.inventory, now + CLOSE_TIMEOUT),
                    Some(target)
                );
                assert!(state.inventory.current_loot.is_none());
                assert!(lifecycle.blocks_open(&state.inventory));
                assert!(!lifecycle.completed(target, 1));
            }
        }
    }

    #[test]
    fn matching_close_only_and_timeout_keeps_inventory_without_fabricating_close() {
        let now = Instant::now();
        let mut lifecycle = LootLifecycle::default();
        let mut world = wow_state::AuthoritativeState::default();
        let a = EntityId(1);
        let b = EntityId(2);
        let opened = |target, ownership| ProtocolObservation::LootOpened { target, ownership };
        lifecycle.observe(&world.inventory, &opened(a, LootOwnership::Bot), now);
        reduce(&mut world, opened(a, LootOwnership::Bot));
        world.inventory.items.insert(7, 3);
        assert_eq!(
            lifecycle.expire(&mut world.inventory, now + Duration::from_secs(4)),
            None
        );
        assert_eq!(
            lifecycle.expire(&mut world.inventory, now + CLOSE_TIMEOUT),
            Some(a)
        );
        assert_eq!(world.inventory.count(7), 3);
        assert!(lifecycle.blocks_open(&world.inventory));
        assert!(!lifecycle.completed(a, 0));
        let close = ProtocolObservation::LootClosed {
            ownership: LootOwnership::Bot,
        };
        lifecycle.observe(&world.inventory, &close, now);
        reduce(&mut world, close.clone());
        assert!(!lifecycle.completed(a, 0));
        assert!(!lifecycle.blocks_open(&world.inventory));
        lifecycle.observe(&world.inventory, &opened(b, LootOwnership::Bot), now);
        reduce(&mut world, opened(b, LootOwnership::Bot));
        lifecycle.observe(&world.inventory, &close, now);
        reduce(&mut world, close);
        assert!(lifecycle.completed(b, 0));
        assert!(!lifecycle.completed(a, 0));
    }
}

#[cfg(test)]
mod movement_handoff_tests {
    use super::*;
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
