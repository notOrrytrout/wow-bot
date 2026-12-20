//! Narrow local diagnostics actions. The normal validator and proxy remain authoritative.
use super::*;
use wow_control_proto::WorkerToProxy;

const MAX_REQUEST_MS: u64 = 60_000;
const ARRIVAL_YARDS: f32 = 5.0;
const OBSERVATION_TIMEOUT: Duration = Duration::from_secs(35);
// Spell-go can precede a channel start. Give the matching cast observations time to settle.
const CAST_SETTLE: Duration = Duration::from_millis(500);

pub(super) struct PendingDebugAction {
    id: u64,
    until: Instant,
    sent_unix_ms: u64,
    stamp: ValidityStamp,
    player: EntityId,
    spell: Option<u32>,
    arrival: Option<WorldPosition>,
    craft: Option<super::crafting::CraftEvidence>,
    observations: CastObservations,
    action_id: ActionId,
    task: TaskId,
    awaiting_stop: Option<AwaitingStop>,
}

struct AwaitingStop {
    id: ActionId,
    request: DebugGameplayRequest,
    permit: mpsc::OwnedPermit<WorkerToProxy>,
}

struct PreparedDebugAction {
    command: GameplayCommand,
    spell: Option<u32>,
    arrival: Option<WorldPosition>,
    craft: Option<super::crafting::CraftEvidence>,
}

#[derive(Default)]
struct CastObservations {
    started: bool,
    updated: bool,
    ended: bool,
    go_at: Option<Instant>,
}

impl LaneEngine {
    fn debug_status(&self, id: u64, status: &str, reason: &str, terminal: bool) {
        self.diagnostic(
            DiagnosticStream::Transition,
            "debug_action_status",
            serde_json::json!({
                "request_id": id, "status": status, "reason": reason, "terminal": terminal,
            }),
        );
    }

    pub(super) fn finish_debug_action(&mut self, status: &str, reason: &str) {
        if let Some(pending) = self.pending_debug.take() {
            self.debug_status(pending.id, status, reason, true);
        }
    }

    fn debug_player(&self) -> Result<EntityId, &'static str> {
        let state = &self.state.authoritative;
        if !self.state.runnable() {
            return Err("paused_or_player_controlled");
        }
        // EnteredWorld is emitted for a server-confirmed world entry. The separate
        // authenticated field is not populated by the configured worker.
        if self.state.activation != ActivationStage::Act || !state.session.in_world {
            return Err("world_unavailable");
        }
        if state.desync.suspect || state.control.mover.is_some() {
            return Err("action_authority_unavailable");
        }
        // World entry is the authoritative lane observation; never infer identity from a selector.
        let player = state
            .session
            .character_guid
            .filter(|id| *id != 0)
            .map(EntityId)
            .ok_or("character_unavailable")?;
        if self.player_life_status() != PlayerLifeStatus::Alive {
            return Err("living_character_unconfirmed");
        }
        Ok(player)
    }

    fn validate_debug_command(
        &self,
        snapshot: &Snapshot,
        id: ActionId,
        task: TaskId,
        command: GameplayCommand,
    ) -> Result<SendableAction, String> {
        let action = ProposedAction {
            id,
            task,
            origin: match command {
                GameplayCommand::PetFollow { .. }
                | GameplayCommand::Fish
                | GameplayCommand::CraftRecipe { .. } => PlanOrigin::Operator,
                _ => PlanOrigin::Llm,
            },
            stamp: self.state.stamp(),
            command,
        };
        match finalize(snapshot, self.validation_context(), action) {
            ValidationOutcome::Sendable(command) => Ok(command),
            ValidationOutcome::Rejected(failure) => Err(failure.code),
            _ => Err("action_not_directly_sendable".into()),
        }
    }

    pub(super) fn start_debug_action(&mut self, request: DebugGameplayRequest) {
        if let Some(current) = &self.pending_debug {
            self.debug_status(
                request.request_id,
                "rejected",
                "another_action_pending",
                request.request_id != current.id,
            );
            return;
        }
        let reject = |engine: &Self, reason: &str| {
            engine.debug_status(request.request_id, "rejected", reason, true)
        };
        let now = Millis::wall_clock_now().0;
        let window_ms = request.expires_unix_ms.saturating_sub(now);
        if request.request_id == 0 || !(1..=MAX_REQUEST_MS).contains(&window_ms) {
            return reject(self, "invalid_or_expired_request");
        }
        if request.expected_worker != self.state.worker {
            return reject(self, "worker_generation_changed");
        }
        self.debug_request_history
            .retain(|(_, expiry)| *expiry > now);
        if self
            .debug_request_history
            .iter()
            .any(|(id, _)| *id == request.request_id)
        {
            return reject(self, "duplicate_request");
        }
        if self.debug_request_history.len() >= 64 {
            return reject(self, "request_history_full");
        }
        let player = match self.debug_player() {
            Ok(player) => player,
            Err(reason) => return reject(self, reason),
        };
        let prepared = match self.prepare_debug_action(player, &request.action, now) {
            Ok(prepared) => prepared,
            Err(reason) => return reject(self, reason),
        };
        let state = &self.state.authoritative;
        let needs_stop = self.pending_movement.is_some();
        if !needs_stop && state.position.moving
            || self.pending_movement.as_ref().is_some_and(|movement| {
                movement.runtime.epoch != self.state.movement_epoch || movement.transport.is_some()
            })
        {
            return reject(self, "movement_not_safe_to_preempt");
        }
        let snapshot = Snapshot::from_state(state);
        let id = ActionId(self.next_action);
        let task = TaskId(self.next_task);
        let action_id = if needs_stop {
            ActionId(id.0.wrapping_add(1).max(1))
        } else {
            id
        };
        let validated =
            match self.validate_debug_command(&snapshot, action_id, task, prepared.command) {
                Ok(action) => action,
                Err(reason) => return reject(self, &reason),
            };
        let Ok(permit) = self.proxy.clone().try_reserve_owned() else {
            return reject(self, "worker_transport_unavailable");
        };
        let submitted_ms = Millis::wall_clock_now().0;
        let remaining_ms = request.expires_unix_ms.saturating_sub(submitted_ms);
        if !(1..=MAX_REQUEST_MS).contains(&remaining_ms) {
            return reject(self, "invalid_or_expired_request");
        }
        let request_id = request.request_id;
        let expires_unix_ms = request.expires_unix_ms;
        let (awaiting_stop, until, status, reason) = if needs_stop {
            let stop = match self.validate_debug_command(
                &snapshot,
                id,
                task,
                GameplayCommand::StopMovement,
            ) {
                Ok(stop) => stop,
                Err(reason) => return reject(self, &reason),
            };
            // The command permit is held until the stop is acknowledged, so a full
            // transport cannot cause us to disrupt movement with nowhere to send the action.
            if self.proxy.try_send(WorkerToProxy::Action(stop)).is_err() {
                return reject(self, "worker_transport_unavailable");
            }
            self.cancel_route_job();
            if let Some(controller) = &self.movement_controller {
                controller.clear_route();
            }
            self.pending_movement = None;
            self.pending_quest_action = None;
            (
                Some(AwaitingStop {
                    id,
                    request,
                    permit,
                }),
                Instant::now() + Duration::from_millis(remaining_ms),
                "stop_queued",
                "awaiting_stop_transport_result",
            )
        } else {
            permit.send(WorkerToProxy::Action(validated));
            (
                None,
                Instant::now() + OBSERVATION_TIMEOUT,
                "queued",
                "worker_transport_enqueued",
            )
        };
        self.next_action = action_id.0.wrapping_add(1).max(1);
        self.next_task = self.next_task.wrapping_add(1).max(1);
        self.debug_request_history
            .push((request_id, expires_unix_ms));
        self.pending_debug = Some(PendingDebugAction {
            id: request_id,
            until,
            sent_unix_ms: submitted_ms,
            stamp: self.state.stamp(),
            player,
            spell: prepared.spell,
            arrival: prepared.arrival,
            craft: prepared.craft,
            observations: CastObservations::default(),
            action_id,
            task,
            awaiting_stop,
        });
        self.debug_status(request_id, status, reason, false);
    }

    fn prepare_debug_action(
        &self,
        player: EntityId,
        action: &DebugGameplayAction,
        now: u64,
    ) -> Result<PreparedDebugAction, &'static str> {
        let state = &self.state.authoritative;
        if state
            .active_casts
            .get(&player)
            .is_some_and(|cast| cast.ends_at_ms > now)
            || self.pending_dismount.is_some()
        {
            return Err("cast_or_dismount_already_active");
        }
        if self.observed_mounted() == Some(true) {
            return Err("dismount_required");
        }
        if let DebugGameplayAction::Craft { recipe } = *action {
            if self.craft.pending() {
                return Err("craft_already_pending");
            }
            let snapshot = Snapshot::from_state(state);
            let verified = wow_policy::gathering::craft_action::ready(&snapshot, recipe)?;
            return Ok(PreparedDebugAction {
                command: GameplayCommand::CraftRecipe { recipe },
                spell: Some(recipe),
                arrival: None,
                craft: Some(super::crafting::CraftEvidence::new(
                    verified,
                    player,
                    &self.state,
                )),
            });
        }
        let (command, spell, arrival) = match *action {
            DebugGameplayAction::Fish => {
                if self.fishing.waiting_for_bobber() {
                    return Err("fishing_attempt_already_active");
                }
                (
                    GameplayCommand::Fish,
                    Some(wow_domain::fishing::SPELL_ID),
                    None,
                )
            }
            DebugGameplayAction::PetFollow { pet } if pet != EntityId(0) => {
                let snapshot = Snapshot::from_state(state);
                if !state
                    .entities
                    .0
                    .get(&player)
                    .is_some_and(|entity| entity.in_combat() == Some(false))
                    || !wow_policy::combat::engagement::attackers(&snapshot).is_empty()
                {
                    return Err("pet_follow_requires_confirmed_calm");
                }
                (GameplayCommand::PetFollow { pet }, None, None)
            }
            DebugGameplayAction::CastSelf { spell } if spell != 0 => (
                GameplayCommand::Cast {
                    spell,
                    target: Some(player),
                },
                Some(spell),
                None,
            ),
            DebugGameplayAction::UseBackpackItem {
                item,
                item_guid,
                backpack_slot,
                channel_spell,
                arrival,
            } if item != 0
                && item_guid.0 != 0
                && channel_spell != 0
                && arrival.point.is_finite()
                && arrival.orientation.is_finite() =>
            {
                if !self
                    .state
                    .mission
                    .permissions
                    .contains(PermissionSet::MAINTENANCE)
                {
                    return Err("permission_denied");
                }
                let inventory = &state.inventory;
                if !inventory.instances_authoritative
                    || inventory
                        .item_metadata
                        .get(&item)
                        .is_none_or(|template| template.use_spell_id != channel_spell)
                {
                    return Err("item_use_not_authoritatively_grounded");
                }
                let Some(origin) = state.position.player else {
                    return Err("origin_unavailable");
                };
                if at_debug_arrival(origin, arrival) {
                    return Err("already_at_expected_arrival");
                }
                (
                    GameplayCommand::UseItemInstance {
                        item,
                        item_guid,
                        backpack_slot,
                        spell: channel_spell,
                        target: None,
                        cast_count: 0,
                    },
                    Some(channel_spell),
                    Some(arrival),
                )
            }
            _ => return Err("invalid_action"),
        };
        if spell.is_some_and(|spell| {
            state
                .capabilities
                .spell_cooldowns
                .get(&spell)
                .is_some_and(|end| *end > now)
        }) {
            return Err("spell_cooldown_active");
        }
        Ok(PreparedDebugAction {
            command,
            spell,
            arrival,
            craft: None,
        })
    }

    pub(super) fn debug_transport_result(&mut self, action: ActionId, accepted: bool) {
        let Some(mut pending) = self.pending_debug.take() else {
            return;
        };
        if let Some(stop) = pending.awaiting_stop.take() {
            if action != stop.id {
                pending.awaiting_stop = Some(stop);
                self.pending_debug = Some(pending);
                return;
            }
            if !accepted {
                self.debug_status(pending.id, "transport_rejected", "stop_rejected", true);
                return;
            }
            let now = Millis::wall_clock_now().0;
            if now >= stop.request.expires_unix_ms || self.proxy.is_closed() {
                self.debug_status(
                    pending.id,
                    "cancelled",
                    "request_expired_or_transport_closed",
                    true,
                );
                return;
            }
            let prepared =
                match self.prepare_debug_action(pending.player, &stop.request.action, now) {
                    Ok(prepared) => prepared,
                    Err(reason) => {
                        self.debug_status(pending.id, "rejected", reason, true);
                        return;
                    }
                };
            let snapshot = Snapshot::from_state(&self.state.authoritative);
            match self.validate_debug_command(
                &snapshot,
                pending.action_id,
                pending.task,
                prepared.command,
            ) {
                Ok(command) => stop.permit.send(WorkerToProxy::Action(command)),
                Err(reason) => {
                    self.debug_status(pending.id, "rejected", &reason, true);
                    return;
                }
            };
            pending.craft = prepared.craft;
            pending.sent_unix_ms = now;
            pending.until = Instant::now() + OBSERVATION_TIMEOUT;
            self.debug_status(
                pending.id,
                "queued",
                "stop_accepted_by_transport_and_action_enqueued",
                false,
            );
            self.pending_debug = Some(pending);
        } else if action != pending.action_id {
            self.pending_debug = Some(pending);
        } else if !accepted {
            self.debug_status(pending.id, "transport_rejected", "action_rejected", true);
        } else if pending.spell.is_none() {
            self.debug_status(
                pending.id,
                "transport_accepted",
                "command_routed_no_gameplay_effect_confirmed",
                true,
            );
        } else {
            self.pending_debug = Some(pending);
        }
    }

    pub(super) fn update_debug_action(&mut self) {
        let Some(action) = self.pending_debug.as_ref() else {
            return;
        };
        let stamp = self.state.stamp();
        if self.debug_player() != Ok(action.player)
            || action.stamp.mission != stamp.mission
            || action.stamp.permission != stamp.permission
            || action.stamp.worker != stamp.worker
            || action.stamp.ownership != stamp.ownership
            || action.stamp.movement != stamp.movement
        {
            self.finish_debug_action("cancelled", "lane_authority_changed");
        } else if let Some(craft) = &action.craft {
            if let Some(result) = craft.result(&self.state) {
                let status = if result == "craft_output_observed" {
                    "craft_finished_observed"
                } else {
                    "craft_unconfirmed"
                };
                self.finish_debug_action(status, result);
            }
        } else if Instant::now() >= action.until {
            self.finish_debug_action("timeout", "required_observation_missing");
        } else if action.arrival.is_none()
            && action
                .observations
                .go_at
                .is_some_and(|go| go.elapsed() >= CAST_SETTLE)
            && (action.observations.ended || !action.observations.updated)
        {
            self.finish_debug_action("cast_finished_observed", "matching_spell_go_observed");
        }
    }

    pub(super) fn observe_debug_action(&mut self, observation: &ProtocolObservation) {
        let Some(action) = self.pending_debug.as_mut() else {
            return;
        };
        if action.awaiting_stop.is_some() {
            if matches!(
                observation,
                ProtocolObservation::WorldChanged { .. }
                    | ProtocolObservation::EnteredWorld { .. }
                    | ProtocolObservation::LeftWorld
            ) {
                self.finish_debug_action("cancelled", "world_session_changed");
            }
            return;
        }
        if let Some(craft) = &mut action.craft {
            if let Some(result) = craft.observe(observation) {
                self.finish_debug_action("craft_unconfirmed", result);
            }
            return;
        }
        let id = action.id;
        let (status, reason, terminal) = match observation {
            ProtocolObservation::CastFailed { spell, target, .. }
                if Some(*spell) == action.spell
                    && target.is_none_or(|target| target == action.player) =>
            {
                ("cast_failed_observed", "matching_cast_failure", true)
            }
            ProtocolObservation::CastStarted {
                caster,
                spell,
                started_at_ms,
                ..
            } if *caster == action.player
                && Some(*spell) == action.spell
                && *started_at_ms >= action.sent_unix_ms =>
            {
                action.observations.started = true;
                if action.observations.go_at.is_some() {
                    // After spell-go, a later start is evidence of a channel still in progress.
                    action.observations.updated = true;
                }
                ("cast_started_observed", "matching_cast_start", false)
            }
            ProtocolObservation::CastFinished { caster, spell }
                if *caster == action.player && Some(*spell) == action.spell =>
            {
                action.observations.go_at.get_or_insert_with(Instant::now);
                ("spell_go_observed", "matching_spell_go", false)
            }
            ProtocolObservation::CastUpdated { caster, ends_at_ms }
                if *caster == action.player
                    && action.spell.is_some()
                    && (action.observations.started || action.observations.go_at.is_some()) =>
            {
                action.observations.updated = true;
                action.observations.ended = *ends_at_ms == 0;
                return;
            }
            ProtocolObservation::WorldChanged {
                character_guid,
                position,
            } if *character_guid == action.player.0
                && action
                    .arrival
                    .is_some_and(|arrival| at_debug_arrival(*position, arrival))
                && action.observations.go_at.is_some() =>
            {
                (
                    "arrival_observed",
                    "matching_world_change_after_spell_go",
                    true,
                )
            }
            ProtocolObservation::WorldChanged { .. }
            | ProtocolObservation::EnteredWorld { .. }
            | ProtocolObservation::LeftWorld => ("cancelled", "world_session_changed", true),
            _ => return,
        };
        if terminal {
            self.finish_debug_action(status, reason);
        } else {
            self.debug_status(id, status, reason, false);
        }
    }
}

fn at_debug_arrival(position: WorldPosition, expected: WorldPosition) -> bool {
    position.map == expected.map
        && Yards::between(position.point, expected.point)
            .is_some_and(|distance| distance.0 <= ARRIVAL_YARDS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::ActivityArbiter;
    use wow_state::{
        entities::EntityState,
        inventory::{InventoryItemInstance, ItemTemplateMetadata},
    };

    fn position(map: u32, x: f32) -> WorldPosition {
        WorldPosition {
            map,
            point: Vec3::new(x, 0.0, 0.0),
            orientation: 0.0,
        }
    }

    fn fixture(capacity: usize, moving: bool) -> (LaneEngine, mpsc::Receiver<WorkerToProxy>) {
        let (_, input) = mpsc::channel(1);
        let (transport, output) = mpsc::channel(capacity);
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(1);
        authoritative.position.player = Some(position(1, 0.0));
        authoritative.position.moving = moving;
        authoritative.capabilities.spells.insert(7);
        authoritative.entities.0.insert(
            EntityId(1),
            EntityState {
                id: EntityId(1),
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        let mut engine = LaneEngine::new(
            LaneState {
                lane: LaneId(1),
                worker: WorkerGeneration(3),
                ownership: OwnershipGeneration::ZERO,
                movement_epoch: MovementEpoch::ZERO,
                mission: Mission::quest(MissionId(1)),
                mission_revision: MissionRevision::ZERO,
                permission_revision: PermissionRevision::ZERO,
                pause: PauseReasons::empty(),
                activation: ActivationStage::Act,
                authoritative,
                activity: ActivityArbiter::default(),
            },
            input,
            transport,
        );
        if moving {
            engine.queue_movement(
                position(1, 20.0).point,
                1.0,
                None,
                PlanOrigin::SystemPolicy,
                QuestWorkRuntime {
                    id: QuestWorkId(1),
                    key: QuestWorkKey::AcquireQuest { quest: None },
                },
                MovementPurpose::SearchArea,
            );
        }
        (engine, output)
    }

    fn request(id: u64, action: DebugGameplayAction) -> DebugGameplayRequest {
        DebugGameplayRequest {
            request_id: id,
            expires_unix_ms: Millis::wall_clock_now().0 + 10_000,
            expected_run_id: "synthetic-test".into(),
            expected_worker: WorkerGeneration(3),
            action,
        }
    }

    #[test]
    fn pet_follow_debug_uses_the_current_owned_pet_and_confirms_only_transport() {
        use wow_state::entities::EntityKind;

        let (mut engine, mut output) = fixture(4, false);
        let player = EntityId(1);
        let pet = EntityId(2);
        let state = &mut engine.state.authoritative;
        state.entities.0.get_mut(&player).unwrap().unit_flags = Some(0);
        state.pet.control_known = true;
        state.pet.guid = Some(pet);
        state.entities.0.insert(
            pet,
            EntityState {
                id: pet,
                kind: EntityKind::Unit,
                summoned_by: Some(player),
                health: Some((50, 50)),
                position: Some(position(1, 2.0)),
                ..Default::default()
            },
        );
        engine.start_debug_action(request(
            1,
            DebugGameplayAction::PetFollow { pet: EntityId(3) },
        ));
        assert!(output.try_recv().is_err());
        engine.start_debug_action(request(2, DebugGameplayAction::PetFollow { pet }));
        let WorkerToProxy::Action(follow) = output.try_recv().unwrap() else {
            panic!("missing typed pet follow");
        };
        assert_eq!(follow.command(), &GameplayCommand::PetFollow { pet });
        assert!(engine.pending_debug.is_some());
        engine.debug_transport_result(ActionId(999), true);
        assert!(engine.pending_debug.is_some());
        engine.debug_transport_result(follow.id(), true);
        assert!(engine.pending_debug.is_none());
        assert!(output.try_recv().is_err());
    }

    #[test]
    fn fishing_debug_requires_gather_permission_and_stops_at_the_cast() {
        let (mut engine, mut output) = fixture(4, false);
        let state = &mut engine.state.authoritative;
        let p = state.entities.0.get_mut(&EntityId(1)).unwrap();
        p.unit_flags = Some(0);
        p.mount_display_id = Some(0);
        p.shapeshift_form = Some(0);
        state.capabilities.can_fish = true;
        state
            .capabilities
            .spells
            .insert(wow_domain::fishing::SPELL_ID);
        state.inventory.equipment_slots_authoritative = true;
        state.inventory.equipped_items.insert(15, 6256);
        state.inventory.item_metadata.insert(
            6256,
            ItemTemplateMetadata {
                item_class: 2,
                subclass: 20,
                ..Default::default()
            },
        );

        engine
            .state
            .mission
            .permissions
            .remove(PermissionSet::GATHER);
        engine.start_debug_action(request(1, DebugGameplayAction::Fish));
        assert!(output.try_recv().is_err());
        engine
            .state
            .mission
            .permissions
            .insert(PermissionSet::GATHER);
        engine.start_debug_action(request(2, DebugGameplayAction::Fish));
        let WorkerToProxy::Action(cast) = output.try_recv().unwrap() else {
            panic!("missing typed fish cast");
        };
        assert_eq!(cast.command(), &GameplayCommand::Fish);
        engine.debug_transport_result(cast.id(), true);
        assert!(engine.pending_debug.is_some(), "an ack isn't a cast result");
        assert!(!engine.fishing.waiting_for_bobber());
        engine.observe_debug_action(&ProtocolObservation::CastFailed {
            spell: wow_domain::fishing::SPELL_ID,
            reason: 1,
            target: None,
        });
        assert!(engine.pending_debug.is_none());
        assert!(output.try_recv().is_err());
    }

    #[tokio::test]
    async fn urgent_direct_threat_cancels_a_debug_action_waiting_behind_stop() {
        use wow_state::entities::EntityKind;

        let (mut engine, mut output) = fixture(4, true);
        engine.start_debug_action(request(1, DebugGameplayAction::CastSelf { spell: 7 }));
        let WorkerToProxy::Action(stop) = output.try_recv().unwrap() else {
            panic!("missing stop");
        };
        assert_eq!(stop.command(), &GameplayCommand::StopMovement);
        assert!(engine.pending_debug.is_some());
        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::EntityUpsert {
                    entity: EntityState {
                        id: EntityId(9),
                        entry: 1123,
                        kind: EntityKind::Unit,
                        hostile: true,
                        target: Some(EntityId(1)),
                        health: Some((100, 100)),
                        position: Some(position(1, 2.0)),
                        ..Default::default()
                    },
                },
            ))
            .await;
        assert!(engine.pending_debug.is_none());
        engine.debug_transport_result(stop.id(), true);
        while let Ok(message) = output.try_recv() {
            if let WorkerToProxy::Action(action) = message {
                assert_ne!(
                    action.command(),
                    &GameplayCommand::Cast {
                        spell: 7,
                        target: Some(EntityId(1))
                    }
                );
            }
        }
    }

    #[test]
    fn invalid_action_never_preempts_owned_movement() {
        let (mut engine, mut output) = fixture(4, true);
        let mut expired = request(1, DebugGameplayAction::CastSelf { spell: 7 });
        expired.expires_unix_ms = 0;
        engine.start_debug_action(expired);
        let mut wrong_worker = request(2, DebugGameplayAction::CastSelf { spell: 7 });
        wrong_worker.expected_worker = WorkerGeneration(4);
        engine.start_debug_action(wrong_worker);
        engine.start_debug_action(request(3, DebugGameplayAction::CastSelf { spell: 8 }));
        engine.state.pause.insert(PauseReasons::PLAYER_CONTROL);
        engine.start_debug_action(request(4, DebugGameplayAction::CastSelf { spell: 7 }));
        assert!(engine.pending_movement.is_some());
        assert!(engine.pending_debug.is_none());
        assert!(output.try_recv().is_err());
    }

    #[test]
    fn preemption_reserves_the_entire_batch_and_preserves_order() {
        let (mut blocked, mut output) = fixture(1, true);
        blocked.start_debug_action(request(1, DebugGameplayAction::CastSelf { spell: 7 }));
        assert!(blocked.pending_movement.is_some());
        assert!(output.try_recv().is_err());

        let (mut engine, mut output) = fixture(2, true);
        engine.start_debug_action(request(1, DebugGameplayAction::CastSelf { spell: 7 }));
        assert!(engine.pending_movement.is_none());
        assert!(engine.pending_debug.is_some());
        let WorkerToProxy::Action(stop) = output.try_recv().unwrap() else {
            panic!("missing stop")
        };
        assert_eq!(stop.command(), &GameplayCommand::StopMovement);
        assert!(output.try_recv().is_err());
        engine.debug_transport_result(stop.id(), true);
        assert!(
            matches!(output.try_recv().unwrap(), WorkerToProxy::Action(action)
            if action.command() == &GameplayCommand::Cast { spell: 7, target: Some(EntityId(1)) })
        );
        engine.start_debug_action(request(2, DebugGameplayAction::CastSelf { spell: 7 }));
        assert!(output.try_recv().is_err());
        engine.state.ownership = OwnershipGeneration(2);
        engine.update_debug_action();
        assert!(engine.pending_debug.is_none());
        engine.start_debug_action(request(1, DebugGameplayAction::CastSelf { spell: 7 }));
        assert!(output.try_recv().is_err());
    }

    #[test]
    fn rejected_stop_does_not_send_the_action() {
        let (mut engine, mut output) = fixture(2, true);
        engine.start_debug_action(request(1, DebugGameplayAction::CastSelf { spell: 7 }));
        let WorkerToProxy::Action(stop) = output.try_recv().unwrap() else {
            panic!("missing stop")
        };
        assert_eq!(stop.command(), &GameplayCommand::StopMovement);
        engine.debug_transport_result(stop.id(), false);
        assert!(engine.pending_debug.is_none());
        assert!(output.try_recv().is_err());
    }

    #[test]
    fn accepted_stop_does_not_override_later_state_or_primary_transport_rejection() {
        let (mut engine, mut output) = fixture(2, true);
        engine.start_debug_action(request(1, DebugGameplayAction::CastSelf { spell: 7 }));
        let WorkerToProxy::Action(stop) = output.try_recv().unwrap() else {
            panic!("missing stop")
        };
        engine.state.authoritative.capabilities.spells.clear();
        engine.debug_transport_result(stop.id(), true);
        assert!(engine.pending_debug.is_none());
        assert!(output.try_recv().is_err());

        let (mut engine, mut output) = fixture(2, false);
        engine.start_debug_action(request(1, DebugGameplayAction::CastSelf { spell: 7 }));
        let WorkerToProxy::Action(cast) = output.try_recv().unwrap() else {
            panic!("missing cast")
        };
        engine.debug_transport_result(ActionId(999), false);
        assert!(engine.pending_debug.is_some());
        engine.debug_transport_result(cast.id(), false);
        assert!(engine.pending_debug.is_none());
    }

    #[tokio::test]
    async fn scheduler_and_other_proposals_wait_for_the_action() {
        let (mut engine, mut output) = fixture(4, false);
        engine.start_debug_action(request(1, DebugGameplayAction::CastSelf { spell: 7 }));
        assert!(output.try_recv().is_ok());
        assert!(engine.tick_mission().await);
        assert!(
            engine
                .propose_command(GameplayCommand::StopMovement, false)
                .await
        );
        assert!(output.try_recv().is_err());
        engine.observe_debug_action(&ProtocolObservation::CastFailed {
            spell: 9,
            reason: 1,
            target: None,
        });
        assert!(engine.pending_debug.is_some());
        engine.observe_debug_action(&ProtocolObservation::CastFailed {
            spell: 7,
            reason: 1,
            target: None,
        });
        assert!(engine.pending_debug.is_none());
    }

    #[test]
    fn item_requires_proven_identity_and_predicted_movement_cannot_confirm_arrival() {
        let (mut engine, mut output) = fixture(4, false);
        let action = DebugGameplayAction::UseBackpackItem {
            item: 3,
            item_guid: EntityId(8),
            backpack_slot: 2,
            channel_spell: 7,
            arrival: position(2, 10.0),
        };
        let inventory = &mut engine.state.authoritative.inventory;
        inventory.instances.insert(
            EntityId(8),
            InventoryItemInstance {
                item: 3,
                guid: EntityId(8),
                backpack_slot: 2,
                count: 1,
            },
        );
        inventory.item_metadata.insert(
            3,
            ItemTemplateMetadata {
                use_spell_id: 7,
                ..Default::default()
            },
        );
        engine.start_debug_action(request(1, action.clone()));
        assert!(output.try_recv().is_err());
        engine.state.authoritative.inventory.instances_authoritative = true;
        engine.start_debug_action(request(2, action));
        assert!(
            matches!(output.try_recv().unwrap(), WorkerToProxy::Action(action)
            if matches!(action.command(), GameplayCommand::UseItemInstance { spell: 7, .. }))
        );
        engine.observe_debug_action(&ProtocolObservation::CastFinished {
            caster: EntityId(1),
            spell: 7,
        });
        engine.observe_debug_action(&ProtocolObservation::PlayerPosition {
            position: position(2, 10.0),
            moving: false,
            flags: 0,
            client_time: 0,
        });
        assert!(engine.pending_debug.is_some());
        engine.observe_debug_action(&ProtocolObservation::WorldChanged {
            character_guid: 1,
            position: position(2, 10.0),
        });
        assert!(engine.pending_debug.is_none());
    }
}
