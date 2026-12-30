//! Narrow local diagnostics actions. The normal validator and proxy remain authoritative.
use super::{debug_processing::ProcessingEvidence, *};
mod vendor;
use vendor::VendorEvidence;
use wow_control_proto::WorkerToProxy;
use wow_domain::gathering::ProfessionItemSelection;

const ARRIVAL_YARDS: f32 = 5.0;
const VENDOR_QUOTE_TTL: Duration = Duration::from_secs(10);
const NEAR_TRANSFER_WINDOW: Duration = Duration::from_secs(2);

/// A local voluntary-work hold, separate from the debug transport receipt so
/// safety, emergency recovery and manual ownership can always take precedence.
pub(super) struct DebugHold {
    player: EntityId,
    stamp: ValidityStamp,
    until: Instant,
}

pub(super) struct PendingDebugAction {
    id: u64,
    sent_unix_ms: u64,
    stamp: ValidityStamp,
    player: EntityId,
    spell: Option<u32>,
    arrival: Option<WorldPosition>,
    evidence: DebugEvidence,
    observations: CastObservations,
    action_id: ActionId,
    task: TaskId,
    transport_accepted: bool,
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
    evidence: DebugEvidence,
}

/// One result tracker per request. Changing the route that admits the
/// request never changes how that action's server result is confirmed.
enum DebugEvidence {
    Standard,
    /// The proxy can acknowledge routing but not a server animation/posture.
    StationaryControl,
    Craft(super::crafting::CraftEvidence),
    Processing(ProcessingEvidence),
    Enchant(super::debug_enchant::EnchantEvidence),
    Vendor(VendorEvidence),
    VendorQuote(EntityId),
}

#[derive(Default)]
struct CastObservations {
    started: bool,
    updated: bool,
    ended: bool,
    go_at: Option<Instant>,
    transfer: Option<TransferReceipt>,
}

enum TransferReceipt {
    WaitingForPosition,
    PositionMatched,
}

impl LaneEngine {
    pub(super) fn refresh_debug_vendor_quote(&mut self, observed: Option<EntityId>, now: Instant) {
        let state = &self.state.authoritative;
        let visible_at_interaction_distance = |vendor| {
            state.session.in_world
                && state.inventory.vendor == Some(vendor)
                && state.position.player.is_some_and(|point| {
                    state.entities.0.get(&vendor).is_some_and(|merchant| {
                        wow_policy::interaction::is_nearby_interactable_unit(merchant, point, 5.0)
                    })
                })
        };
        if let Some(vendor) = observed {
            self.debug_vendor_quote =
                visible_at_interaction_distance(vendor).then_some((vendor, now));
        } else if self.debug_vendor_quote.is_some_and(|(vendor, at)| {
            now.saturating_duration_since(at) >= VENDOR_QUOTE_TTL
                || !visible_at_interaction_distance(vendor)
        }) {
            self.debug_vendor_quote = None;
        }
    }

    pub fn with_debug_receipts(
        mut self,
        sender: mpsc::Sender<wow_control_proto::DebugReceiptUpdate>,
    ) -> Self {
        self.debug_receipts = Some(sender);
        self
    }

    fn debug_status(&self, id: u64, status: &str, reason: &str, terminal: bool) {
        self.send_debug_receipt(id, status, reason, terminal, None);
        self.diagnostic(
            DiagnosticStream::Transition,
            "debug_action_status",
            serde_json::json!({
                "request_id": id, "status": status, "reason": reason, "terminal": terminal,
            }),
        );
    }

    fn send_debug_receipt(
        &self,
        id: u64,
        status: &str,
        reason: &str,
        terminal: bool,
        vendor_quote: Option<wow_control_proto::DebugVendorQuote>,
    ) {
        if let Some(sender) = &self.debug_receipts {
            let _ = sender.try_send(wow_control_proto::DebugReceiptUpdate {
                request_id: id,
                status: status.into(),
                reason: reason.into(),
                terminal,
                vendor_quote,
            });
        }
    }

    pub(super) fn debug_loot_action_matches(&self, action: ActionId) -> bool {
        self.pending_debug.as_ref().is_some_and(|pending| {
            pending.action_id == action
                && pending.awaiting_stop.is_none()
                && matches!(pending.evidence, DebugEvidence::Processing(_))
        })
    }

    pub(super) fn debug_action_blocks_movement(&self) -> bool {
        self.pending_debug
            .as_ref()
            .is_some_and(|pending| pending.awaiting_stop.is_some() || pending.arrival.is_some())
    }

    pub(super) fn debug_action_conflicts(&self, command: &GameplayCommand) -> bool {
        let Some(pending) = self.pending_debug.as_ref() else {
            return false;
        };
        if self.debug_action_blocks_movement()
            && matches!(
                command,
                GameplayCommand::MoveTo(_)
                    | GameplayCommand::FaceDirection { .. }
                    | GameplayCommand::StopMovement
            )
        {
            return true;
        }
        if matches!(command, GameplayCommand::Cast { spell, .. } if Some(*spell) == pending.spell) {
            return true;
        }
        match &pending.evidence {
            DebugEvidence::Vendor(_) | DebugEvidence::VendorQuote(_) => matches!(
                command,
                GameplayCommand::VendorBuy { .. }
                    | GameplayCommand::VendorSell { .. }
                    | GameplayCommand::VendorList { .. }
                    | GameplayCommand::Interact(_)
            ),
            DebugEvidence::Craft(_) | DebugEvidence::Processing(_) | DebugEvidence::Enchant(_) => {
                matches!(
                    command,
                    GameplayCommand::CraftRecipe { .. }
                        | GameplayCommand::ProcessProfessionItem { .. }
                        | GameplayCommand::EnchantEquipment { .. }
                        | GameplayCommand::UseItemInstance { .. }
                        | GameplayCommand::UseItem { .. }
                        | GameplayCommand::EquipItem { .. }
                        | GameplayCommand::VendorBuy { .. }
                        | GameplayCommand::VendorSell { .. }
                )
            }
            DebugEvidence::Standard | DebugEvidence::StationaryControl => false,
        }
    }

    pub(super) fn finish_debug_action(&mut self, status: &str, reason: &str) {
        if let Some(pending) = self.pending_debug.take() {
            self.debug_status(pending.id, status, reason, true);
        }
    }

    fn debug_player(&self) -> Result<EntityId, &'static str> {
        if !self.durable_memory.gameplay_ready() {
            return Err("required_memory_backend_unverified");
        }
        if self.login_started.is_some() {
            return Err("login_pending");
        }
        if !self.state.runnable() {
            return Err("paused_or_player_controlled");
        }
        self.debug_character()
    }

    fn debug_character(&self) -> Result<EntityId, &'static str> {
        let state = &self.state.authoritative;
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
        // Both immediate and reserved post-stop commands pass this same
        // validator before the actual send. A physical hold is independent of
        // the legacy semantic window, and does not block unrelated debug work.
        if self.physical_loot_blocks_command(&command) {
            return Err("physical_loot_request_unresolved".to_owned());
        }
        if matches!(&command, GameplayCommand::ProcessProfessionItem { .. })
            && self.loot_lifecycle.blocks_open(&snapshot.state.inventory)
        {
            return Err("loot_window_busy_or_closure_unconfirmed".to_owned());
        }
        let action = ProposedAction {
            id,
            task,
            origin: match command {
                GameplayCommand::PetFollow { .. }
                | GameplayCommand::Emote { .. }
                | GameplayCommand::Posture { .. }
                | GameplayCommand::Fish
                | GameplayCommand::CraftRecipe { .. }
                | GameplayCommand::ProcessProfessionItem { .. }
                | GameplayCommand::EnchantEquipment { .. }
                | GameplayCommand::VendorList { .. }
                | GameplayCommand::VendorBuy { .. }
                | GameplayCommand::VendorSell { .. } => PlanOrigin::Operator,
                _ => PlanOrigin::Llm,
            },
            stamp: self.state.stamp(),
            command,
        };
        let context = self.validation_context();
        let result = if matches!(
            action.command,
            GameplayCommand::VendorBuy { .. } | GameplayCommand::VendorSell { .. }
        ) {
            crate::action::validation::ActionValidator::validate_debug_vendor(
                snapshot, context, action,
            )
        } else if matches!(
            action.command,
            GameplayCommand::Emote { .. } | GameplayCommand::Posture { .. }
        ) {
            crate::action::validation::ActionValidator::validate_debug_stationary_control(
                snapshot, context, action,
            )
        } else {
            finalize(snapshot, context, action)
        };
        match result {
            ValidationOutcome::Sendable(command) => Ok(command),
            ValidationOutcome::Rejected(failure) => Err(failure.code),
            _ => Err("action_not_directly_sendable".into()),
        }
    }

    fn debug_authority_current(&self, player: EntityId, expected: ValidityStamp) -> bool {
        let stamp = self.state.stamp();
        self.debug_player() == Ok(player)
            && !self.world_transfer_held
            && expected.mission == stamp.mission
            && expected.permission == stamp.permission
            && expected.worker == stamp.worker
            && expected.ownership == stamp.ownership
            && expected.movement == stamp.movement
    }

    fn debug_hold_valid(&self, hold: &DebugHold, now: Instant) -> bool {
        now < hold.until && self.debug_authority_current(hold.player, hold.stamp)
    }

    pub(super) fn clear_debug_hold(&mut self) {
        self.debug_hold = None;
    }

    pub(super) fn debug_hold_active(&mut self) -> bool {
        if self
            .debug_hold
            .as_ref()
            .is_some_and(|hold| self.debug_hold_valid(hold, Instant::now()))
        {
            true
        } else {
            self.clear_debug_hold();
            false
        }
    }

    pub(super) fn debug_hold_remaining_ms(&self, now: Instant) -> Option<u64> {
        self.debug_hold
            .as_ref()
            .filter(|hold| self.debug_hold_valid(hold, now))
            .map(|hold| hold.until.saturating_duration_since(now).as_millis() as u64)
    }

    fn debug_local_route_control_safe(&self, snapshot: &Snapshot) -> bool {
        let state = &snapshot.state;
        let surface = state.position.player.and_then(|position| {
            self.movement_controller
                .as_ref()
                .and_then(|controller| controller.surface_kind_at(position))
        });
        !self.world_transfer_held
            && !self.taxi_travel.holds_activation()
            && self.pending_dismount.is_none()
            && self.pending_facing.is_none()
            && self.pending_quest_action.is_none()
            && self.pending_travel_preparation.is_none()
            && self.pending_travel_recovery.is_none()
            && self.active_player_recovery.is_none()
            && !self.craft.pending()
            && !self.fishing.waiting_for_bobber()
            && !self.travel_cleanup_required()
            && crate::action::validation::debug_local_character_is_safe(snapshot, false)
            && wow_policy::travel::surface_safety(Some(state.position.flags), surface)
                != wow_policy::travel::SurfaceSafety::Unsafe
    }

    fn debug_owned_voluntary_route(&self, movement: &PendingMovement) -> bool {
        movement.runtime.epoch == self.state.movement_epoch
            && movement.runtime.owner == TaskId(movement.work.id.0)
            && !movement.purpose.recovery()
            && movement.transport.is_none()
            && movement.airborne_hold.is_none()
    }

    fn enqueue_debug_route_stop(&mut self, snapshot: &Snapshot) -> Result<(), String> {
        let id = ActionId(self.next_action);
        let task = TaskId(self.next_task);
        let stop =
            self.validate_debug_command(snapshot, id, task, GameplayCommand::StopMovement)?;
        self.proxy
            .try_send(WorkerToProxy::Action(stop))
            .map_err(|_| "worker_transport_unavailable".to_owned())?;
        self.next_action = self.next_action.wrapping_add(1).max(1);
        self.next_task = self.next_task.wrapping_add(1).max(1);
        Ok(())
    }

    fn arm_debug_hold(&mut self, player: EntityId, seconds: u16) -> Result<(), String> {
        if !valid_debug_hold_seconds(seconds) {
            return Err("invalid_hold_duration".into());
        }
        if self.debug_hold_active() {
            return Err("hold_already_active".into());
        }
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        if !self.debug_local_route_control_safe(&snapshot) {
            return Err("hold_requires_calm_grounded_character".into());
        }
        if let Some(movement) = self.pending_movement.as_ref() {
            if !self.debug_owned_voluntary_route(movement) {
                return Err("hold_cannot_preempt_recovery_or_unowned_movement".into());
            }
            // Stop only an owned route, not a manually moving character.
            // Enqueue before revoking the lease so unavailable transport
            // cannot masquerade as a successful hold request.
            self.enqueue_debug_route_stop(&snapshot)?;
            self.cancel_route_job();
            if let Some(controller) = &self.movement_controller {
                controller.clear_route();
            }
            self.local_vision.clear();
            self.pending_movement = None;
        } else if snapshot.state.position.moving {
            return Err("movement_not_safe_to_preempt".into());
        }
        self.debug_hold = Some(DebugHold {
            player,
            stamp: self.state.stamp(),
            until: Instant::now() + Duration::from_secs(u64::from(seconds)),
        });
        Ok(())
    }

    fn request_debug_replan(&mut self) -> Result<(), String> {
        if self.debug_hold_active() {
            return Err("hold_already_active".into());
        }
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        if !self.debug_local_route_control_safe(&snapshot)
            || !self.state.mission.permissions.contains(PermissionSet::MOVE)
            || self
                .movement_controller
                .as_ref()
                .is_none_or(|controller| !controller.has_navigation_data())
        {
            return Err("replan_requires_calm_grounded_navigation".into());
        }
        let movement = self
            .pending_movement
            .as_ref()
            .ok_or("owned_route_unavailable")?;
        if !self.debug_owned_voluntary_route(movement)
            || !movement.destination_map_known
            || !movement.destination.point.is_finite()
            || !snapshot
                .state
                .position
                .player
                .is_some_and(|position| position.map == movement.destination.map)
        {
            return Err("route_not_safe_to_replan".into());
        }
        if movement.awaiting_progress || snapshot.state.position.moving {
            self.enqueue_debug_route_stop(&snapshot)?;
        }
        self.cancel_route_job();
        if let Some(controller) = &self.movement_controller {
            controller.clear_route();
        }
        self.local_vision.clear();
        if let Some(movement) = self.pending_movement.as_mut() {
            // Preserve semantic work, destination, retries, operation budget
            // and resume action. Only route-local evidence is invalidated.
            movement.reset_route_progress();
            movement.vision_via = None;
            movement.retry.vision_blocked_since = None;
            movement.lifecycle = Default::default();
        }
        Ok(())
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
        if self.profession_materials.purchase_pending() {
            return reject(self, "craft_material_purchase_pending");
        }
        let now = Millis::wall_clock_now().0;
        if request.request_id == 0 {
            return reject(self, "invalid_request_id");
        }
        if !request.authorization_current(now) {
            return reject(self, "invalid_or_expired_request");
        }
        if request.expected_worker != self.state.worker {
            return reject(self, "worker_generation_changed");
        }
        if self.debug_request_history.contains(&request.request_id) {
            return reject(self, "duplicate_request");
        }
        let player = match self.debug_player() {
            Ok(player) => player,
            Err(reason) => return reject(self, reason),
        };
        let local = match &request.action {
            DebugGameplayAction::Hold { seconds } => Some(
                self.arm_debug_hold(player, *seconds)
                    .map(|_| ("hold_armed", "local_scheduler_hold_armed")),
            ),
            DebugGameplayAction::ReplanRoute {} => Some(self.request_debug_replan().map(|_| {
                (
                    "replan_requested",
                    "current_route_invalidated_destination_preserved",
                )
            })),
            _ => None,
        };
        if let Some(result) = local {
            match result {
                Ok((status, reason)) => {
                    self.debug_request_history.insert(request.request_id);
                    self.debug_status(request.request_id, status, reason, true);
                }
                Err(reason) => reject(self, &reason),
            }
            return;
        }
        if let Some(result) =
            super::debug_profession::mission(&request.action, MissionId(request.request_id))
        {
            let mission = match result {
                Ok(mission) => mission,
                Err(reason) => return reject(self, reason),
            };
            if !super::debug_profession::safe_to_install(self, player) {
                return reject(
                    self,
                    "profession_mission_requires_calm_stationary_character",
                );
            }
            if !request.authorization_current(Millis::wall_clock_now().0) {
                return reject(self, "invalid_or_expired_request");
            }
            self.debug_request_history.insert(request.request_id);
            self.install_mission(mission);
            self.debug_status(
                request.request_id,
                "mission_installed",
                "normal_profession_policy_will_run",
                true,
            );
            return;
        }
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
        self.debug_status(
            request.request_id,
            "validated",
            "worker_validation_passed",
            false,
        );
        let Ok(permit) = self.proxy.clone().try_reserve_owned() else {
            return reject(self, "worker_transport_unavailable");
        };
        let submitted_ms = Millis::wall_clock_now().0;
        if !request.authorization_current(submitted_ms) {
            return reject(self, "invalid_or_expired_request");
        }
        let request_id = request.request_id;
        let (awaiting_stop, status, reason) = if needs_stop {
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
                "stop_queued",
                "awaiting_stop_transport_result",
            )
        } else {
            let loot_intent = self.capture_local_loot_intent(&validated);
            permit.send(WorkerToProxy::Action(validated));
            self.record_local_loot_sent(loot_intent);
            (None, "queued", "worker_transport_enqueued")
        };
        self.next_action = action_id.0.wrapping_add(1).max(1);
        self.next_task = self.next_task.wrapping_add(1).max(1);
        self.debug_request_history.insert(request_id);
        self.pending_debug = Some(PendingDebugAction {
            id: request_id,
            sent_unix_ms: submitted_ms,
            stamp: self.state.stamp(),
            player,
            spell: prepared.spell,
            arrival: prepared.arrival,
            evidence: prepared.evidence,
            observations: CastObservations::default(),
            action_id,
            task,
            transport_accepted: false,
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
        let stationary_control = match *action {
            DebugGameplayAction::Emote { emote } => Some((
                GameplayCommand::Emote { emote },
                "emote_requires_stationary_idle_character",
                "emote_requires_grounded_character",
            )),
            DebugGameplayAction::Posture { posture } => Some((
                GameplayCommand::Posture { posture },
                "posture_requires_stationary_idle_character",
                "posture_requires_grounded_character",
            )),
            _ => None,
        };
        if let Some((command, idle_reason, grounded_reason)) = stationary_control {
            // Optional stationary controls never acquire a route, stop a
            // player, dismount, or interrupt an already active action.
            if self.pending_movement.is_some()
                || self.pending_facing.is_some()
                || self.pending_quest_action.is_some()
                || self.pending_travel_preparation.is_some()
                || self.pending_travel_recovery.is_some()
                || self.active_player_recovery.is_some()
                || self.craft.pending()
                || self.fishing.waiting_for_bobber()
                || self.world_transfer_held
                || self.taxi_travel.holds_activation()
                || !self.observed_travel_forms().is_empty()
            {
                return Err(idle_reason);
            }
            let surface = state.position.player.and_then(|position| {
                self.movement_controller
                    .as_ref()
                    .and_then(|controller| controller.surface_kind_at(position))
            });
            if wow_policy::travel::surface_safety(Some(state.position.flags), surface)
                == wow_policy::travel::SurfaceSafety::Unsafe
            {
                return Err(grounded_reason);
            }
            return Ok(PreparedDebugAction {
                command,
                spell: None,
                arrival: None,
                evidence: DebugEvidence::StationaryControl,
            });
        }
        if let DebugGameplayAction::VendorList { vendor } = *action {
            if self.craft.pending()
                || self.fishing.waiting_for_bobber()
                || self.bag_relief_sale_pending.is_some()
                || self.recovery_vendor_buy_pending.is_some()
            {
                return Err("vendor_action_already_pending");
            }
            VendorEvidence::check_nearby_vendor(state, player, vendor)?;
            return Ok(PreparedDebugAction {
                command: GameplayCommand::VendorList { vendor },
                spell: None,
                arrival: None,
                evidence: DebugEvidence::VendorQuote(vendor),
            });
        }
        if matches!(
            action,
            DebugGameplayAction::VendorBuy { .. } | DebugGameplayAction::VendorSell { .. }
        ) {
            if !self
                .state
                .mission
                .permissions
                .contains(PermissionSet::MAINTENANCE)
            {
                return Err("permission_denied");
            }
            if self.craft.pending()
                || self.fishing.waiting_for_bobber()
                || self.bag_relief_sale_pending.is_some()
                || self.recovery_vendor_buy_pending.is_some()
            {
                return Err("vendor_action_already_pending");
            }
            let selected_vendor = match *action {
                DebugGameplayAction::VendorBuy { vendor, .. }
                | DebugGameplayAction::VendorSell { vendor, .. } => vendor,
                _ => unreachable!("only typed vendor trades enter this branch"),
            };
            if !self.debug_vendor_quote.is_some_and(|(vendor, at)| {
                vendor == selected_vendor
                    && state.inventory.vendor == Some(vendor)
                    && at.elapsed() < VENDOR_QUOTE_TTL
            }) {
                return Err("vendor_quote_stale_or_missing");
            }
            let (command, evidence) = VendorEvidence::prepare(state, player, action)?;
            return Ok(PreparedDebugAction {
                command,
                spell: None,
                arrival: None,
                evidence: DebugEvidence::Vendor(evidence),
            });
        }
        if let DebugGameplayAction::ProcessProfessionItem {
            operation,
            item,
            item_guid,
            backpack_slot,
            stack_count,
        } = *action
        {
            if self.craft.pending() || self.fishing.waiting_for_bobber() {
                return Err("another_profession_attempt_pending");
            }
            let selection = ProfessionItemSelection {
                item,
                item_guid,
                backpack_slot,
                stack_count,
            };
            wow_policy::gathering::processing::ready(
                &Snapshot::from_state(state),
                operation,
                selection,
            )?;
            return Ok(PreparedDebugAction {
                command: GameplayCommand::ProcessProfessionItem {
                    operation,
                    selection,
                },
                spell: Some(operation.spell()),
                arrival: None,
                evidence: DebugEvidence::Processing(ProcessingEvidence::new(
                    operation,
                    selection,
                    player,
                    &self.state,
                )),
            });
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
                evidence: DebugEvidence::Craft(super::crafting::CraftEvidence::new(
                    verified,
                    player,
                    &self.state,
                )),
            });
        }
        if let DebugGameplayAction::EnchantEquipment {
            spell,
            item_guid,
            expected_current_enchant,
        } = *action
        {
            if self.craft.pending() || self.fishing.waiting_for_bobber() {
                return Err("another_profession_attempt_is_active");
            }
            let snapshot = Snapshot::from_state(state);
            let evidence = super::debug_enchant::EnchantEvidence::prepare(
                &snapshot,
                spell,
                item_guid,
                expected_current_enchant,
            )?;
            return Ok(PreparedDebugAction {
                command: GameplayCommand::EnchantEquipment {
                    spell,
                    item_guid,
                    expected_current_enchant,
                },
                spell: Some(spell),
                arrival: None,
                evidence: DebugEvidence::Enchant(evidence),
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
            evidence: DebugEvidence::Standard,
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
            // A transport receipt cannot renew the original request's authority.
            if !self.debug_authority_current(pending.player, pending.stamp) {
                self.debug_status(pending.id, "cancelled", "lane_authority_changed", true);
                return;
            }
            if !accepted {
                self.debug_status(pending.id, "transport_rejected", "stop_rejected", true);
                return;
            }
            let now = Millis::wall_clock_now().0;
            if self.proxy.is_closed() {
                self.debug_status(pending.id, "cancelled", "transport_closed", true);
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
                Ok(command) => {
                    if !stop
                        .request
                        .authorization_current(Millis::wall_clock_now().0)
                    {
                        self.debug_status(pending.id, "cancelled", "debug_action_expired", true);
                        return;
                    }
                    let loot_intent = self.capture_local_loot_intent(&command);
                    stop.permit.send(WorkerToProxy::Action(command));
                    self.record_local_loot_sent(loot_intent);
                }
                Err(reason) => {
                    self.debug_status(pending.id, "rejected", &reason, true);
                    return;
                }
            };
            pending.evidence = prepared.evidence;
            pending.sent_unix_ms = now;
            self.debug_status(
                pending.id,
                "queued",
                "stop_accepted_by_transport_and_action_enqueued",
                false,
            );
            self.pending_debug = Some(pending);
        } else if action != pending.action_id || pending.transport_accepted {
            // A receipt for an old action, or a duplicate of an accepted receipt,
            // cannot change the outcome. Still wait for the required observations.
            self.pending_debug = Some(pending);
        } else if !accepted {
            self.debug_status(pending.id, "transport_rejected", "action_rejected", true);
        } else if matches!(pending.evidence, DebugEvidence::StationaryControl)
            || (pending.spell.is_none() && matches!(pending.evidence, DebugEvidence::Standard))
        {
            if !self.debug_authority_current(pending.player, pending.stamp) {
                self.debug_status(pending.id, "cancelled", "lane_authority_changed", true);
            } else {
                self.debug_status(
                    pending.id,
                    "transport_accepted",
                    "command_routed_no_gameplay_effect_confirmed",
                    true,
                );
            }
        } else {
            pending.transport_accepted = true;
            self.debug_status(pending.id, "dispatched", "proxy_transport_accepted", false);
            self.pending_debug = Some(pending);
        }
    }

    pub(super) fn update_debug_action(&mut self) {
        let Some(action) = self.pending_debug.as_ref() else {
            return;
        };
        let stamp = self.state.stamp();
        if action.stamp.mission != stamp.mission
            || action.stamp.permission != stamp.permission
            || action.stamp.worker != stamp.worker
            || action.stamp.ownership != stamp.ownership
        {
            self.finish_debug_action("cancelled", "lane_authority_changed");
            return;
        }
        // A near teleport fences movement for one epoch. Only retain the
        // receipt during the fence. Never issue another command here.
        if action.arrival.is_some()
            && action
                .observations
                .go_at
                .is_some_and(|at| at.elapsed() < NEAR_TRANSFER_WINDOW)
            && stamp.movement == action.stamp.movement.next()
        {
            if self.state.pause == PauseReasons::PLAYER_CONTROL
                && self.debug_character() == Ok(action.player)
            {
                if let Some(pending) = &mut self.pending_debug {
                    pending
                        .observations
                        .transfer
                        .get_or_insert(TransferReceipt::WaitingForPosition);
                }
                return;
            }
            if matches!(
                action.observations.transfer,
                Some(TransferReceipt::PositionMatched)
            ) && self.debug_player() == Ok(action.player)
            {
                self.finish_debug_action("arrival_observed", "matching_position_after_transfer");
                return;
            }
        }
        if self.debug_player() != Ok(action.player) || action.stamp.movement != stamp.movement {
            self.finish_debug_action("cancelled", "lane_authority_changed");
            return;
        }
        if self.proxy.is_closed() {
            self.finish_debug_action("cancelled", "transport_closed");
            return;
        }
        if action.awaiting_stop.is_some() {
            return;
        }
        let terminal = match &action.evidence {
            DebugEvidence::Vendor(vendor) if vendor.corroborated(&self.state.authoritative) => {
                Some(("vendor_delta_observed", vendor.confirmation_reason()))
            }
            DebugEvidence::Processing(evidence) if evidence.finished(&self.state) => Some((
                "processing_finished_observed",
                "processing_consumed_and_loot_closed",
            )),
            DebugEvidence::Craft(craft) => craft.result(&self.state).map(|result| {
                let status = if result == "craft_output_observed" {
                    "craft_finished_observed"
                } else {
                    "craft_unconfirmed"
                };
                (status, result)
            }),
            DebugEvidence::Enchant(enchant)
                if action.observations.go_at.is_some()
                    && enchant.finished(&self.state.authoritative) =>
            {
                Some((
                    "enchant_finished_observed",
                    "matching_permanent_enchant_on_selected_guid",
                ))
            }
            DebugEvidence::Standard
                if action.arrival.is_none()
                    && action.observations.go_at.is_some()
                    && (action.observations.ended || !action.observations.updated) =>
            {
                // Spell-go is direct evidence, not confirmation of an item,
                // channel, or other gameplay effect from elapsed silence.
                Some(("spell_go_observed", "matching_spell_go_observed"))
            }
            _ => None,
        };
        if let Some((status, reason)) = terminal {
            self.finish_debug_action(status, reason);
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
        if let DebugEvidence::VendorQuote(expected) = action.evidence {
            if let ProtocolObservation::VendorInventory { vendor, offers } = observation
                && *vendor == expected
            {
                let id = action.id;
                self.pending_debug = None;
                let cap = wow_control_proto::MAX_RECEIPT_VENDOR_OFFERS;
                let quote = wow_control_proto::DebugVendorQuote {
                    vendor: *vendor,
                    offers: offers.iter().take(cap).cloned().collect(),
                    offers_truncated: offers.len() > cap,
                };
                let status = "vendor_quote_observed";
                let reason = "matching_current_vendor_list";
                self.diagnostic(
                    DiagnosticStream::Transition,
                    "debug_action_status",
                    serde_json::json!({
                        "request_id": id, "status": status,
                        "reason": reason, "terminal": true,
                        "vendor": quote.vendor, "offers": quote.offers,
                        "offers_truncated": quote.offers_truncated,
                    }),
                );
                self.send_debug_receipt(id, status, reason, true, Some(quote));
            } else if matches!(
                observation,
                ProtocolObservation::VendorClosed
                    | ProtocolObservation::WorldChanged { .. }
                    | ProtocolObservation::EnteredWorld { .. }
                    | ProtocolObservation::LeftWorld
            ) {
                self.finish_debug_action("cancelled", "vendor_or_world_changed");
            }
            return;
        }
        let tracked = match &mut action.evidence {
            DebugEvidence::Vendor(evidence) => Some(
                (!evidence.observe(observation))
                    .then_some(("cancelled", "vendor_or_world_changed")),
            ),
            DebugEvidence::Processing(evidence) => Some(evidence.observe(observation)),
            DebugEvidence::Craft(evidence) => Some(
                evidence
                    .observe(observation)
                    .map(|result| ("craft_unconfirmed", result)),
            ),
            DebugEvidence::Standard
            | DebugEvidence::StationaryControl
            | DebugEvidence::Enchant(_)
            | DebugEvidence::VendorQuote(_) => None,
        };
        if let Some(terminal) = tracked {
            if let Some((status, reason)) = terminal {
                self.finish_debug_action(status, reason);
            }
            return;
        }
        let id = action.id;
        let (status, reason, terminal) = match observation {
            ProtocolObservation::CastFailed { spell, target, .. }
                if Some(*spell) == action.spell
                    && target.is_none_or(|target| {
                        target == action.player
                            || matches!(&action.evidence, DebugEvidence::Enchant(enchant) if target == enchant.guid)
                    }) =>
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
            ProtocolObservation::PlayerPosition { position, .. }
                if action.observations.transfer.is_some() =>
            {
                if action.arrival.is_some_and(|arrival| at_debug_arrival(*position, arrival)) {
                    action.observations.transfer = Some(TransferReceipt::PositionMatched);
                    return;
                }
                ("cancelled", "transfer_destination_mismatch", true)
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
        engine.seed_test_empty_physical_loot();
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

    #[tokio::test]
    async fn pending_login_blocks_queued_route_and_debug_stop() {
        let (mut engine, mut output) = fixture(8, true);
        engine.login_started = Some(Instant::now());
        assert!(engine.tick_movement().await);
        assert!(engine.pending_movement.is_some());
        engine.start_debug_action(request(70, DebugGameplayAction::CastSelf { spell: 7 }));
        assert!(engine.pending_debug.is_none());
        assert!(output.try_recv().is_err());
    }

    #[tokio::test]
    async fn confirmed_death_drops_optional_debug_but_respects_lane_pause() {
        let (mut engine, mut output) = fixture(8, false);
        engine.start_debug_action(request(70, DebugGameplayAction::CastSelf { spell: 7 }));
        assert!(engine.pending_debug.is_some());
        assert!(
            output.try_recv().is_ok(),
            "debug cast was queued while alive"
        );
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .health = Some((0, 100));
        engine.state.pause.insert(PauseReasons::OPERATOR);
        engine.tick_mission().await;
        assert!(engine.pending_debug.is_none());
        assert!(
            output.try_recv().is_err(),
            "pause must suppress death actions"
        );

        // Exercise the unpaused case independently with a fresh in-flight
        // request, rather than relying on the pause to have cleared it first.
        let (mut engine, mut output) = fixture(8, false);
        engine.start_debug_action(request(71, DebugGameplayAction::CastSelf { spell: 7 }));
        assert!(engine.pending_debug.is_some());
        assert!(output.try_recv().is_ok());
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .health = Some((0, 100));
        engine.tick_mission().await;
        assert!(engine.pending_debug.is_none());
        assert!(
            matches!(output.try_recv(), Ok(WorkerToProxy::Action(action)) if action.command() == &GameplayCommand::ReleaseSpirit)
        );
    }

    fn request(id: u64, action: DebugGameplayAction) -> DebugGameplayRequest {
        DebugGameplayRequest {
            request_id: id,
            expires_unix_ms: Millis::wall_clock_now().0
                + DebugGameplayRequest::OPERATOR_AUTHORIZATION_MS,
            expected_run_id: "synthetic-test".into(),
            expected_worker: WorkerGeneration(3),
            action,
        }
    }

    fn emote_fixture(moving_route: bool) -> (LaneEngine, mpsc::Receiver<WorkerToProxy>) {
        let (mut engine, output) = fixture(8, moving_route);
        let state = &mut engine.state.authoritative;
        state.session.world_entry_revision = Some(state.revision);
        state.position.moving = false;
        state.transport.attached = Some(false);
        let player = state.entities.0.get_mut(&EntityId(1)).unwrap();
        player.kind = wow_state::entities::EntityKind::Player;
        player.position = state.position.player;
        player.unit_flags = Some(0);
        player.mount_display_id = Some(0);
        player.movement_flags = Some(0);
        (engine, output)
    }

    #[tokio::test]
    async fn bounded_hold_stops_only_the_owned_route_and_suppresses_voluntary_work() {
        let (engine, mut output) = emote_fixture(true);
        let (receipts_tx, mut receipts) = mpsc::channel(8);
        let mut engine = engine.with_debug_receipts(receipts_tx);
        engine.start_debug_action(request(31, DebugGameplayAction::Hold { seconds: 5 }));
        assert!(engine.debug_hold_active());
        assert!(
            engine
                .debug_hold_remaining_ms(Instant::now())
                .is_some_and(|ms| ms <= 5_000)
        );
        assert!(engine.pending_movement.is_none());
        assert!(
            engine.pending_debug.is_none(),
            "hold must not block emergency recovery via the debug transport wait"
        );
        assert!(
            matches!(output.try_recv(), Ok(WorkerToProxy::Action(action)) if action.command() == &GameplayCommand::StopMovement)
        );
        let receipt = receipts.try_recv().unwrap();
        assert_eq!(
            (
                receipt.status.as_str(),
                receipt.reason.as_str(),
                receipt.terminal
            ),
            ("hold_armed", "local_scheduler_hold_armed", true)
        );
        assert!(engine.tick_mission().await);
        assert!(engine.pending_movement.is_none());
        assert!(output.try_recv().is_err());
        engine.debug_hold.as_mut().unwrap().until = Instant::now();
        assert!(!engine.debug_hold_active());
        assert!(engine.debug_hold.is_none());
    }

    #[tokio::test]
    async fn hold_does_not_block_death_recovery_or_survive_authority_fence() {
        for fence in [false, true] {
            let (mut engine, mut output) = emote_fixture(false);
            engine.start_debug_action(request(1, DebugGameplayAction::Hold { seconds: 10 }));
            assert!(engine.debug_hold_active());
            assert!(output.try_recv().is_err(), "idle hold requires no packet");
            if fence {
                engine
                    .handle(LaneMessage::MovementFence(
                        engine.state.movement_epoch.next(),
                    ))
                    .await;
                assert!(engine.debug_hold.is_none());
            } else {
                engine
                    .state
                    .authoritative
                    .entities
                    .0
                    .get_mut(&EntityId(1))
                    .unwrap()
                    .health = Some((0, 100));
                engine.tick_mission().await;
                assert!(engine.debug_hold.is_none());
                assert!(
                    matches!(output.try_recv(), Ok(WorkerToProxy::Action(action)) if action.command() == &GameplayCommand::ReleaseSpirit)
                );
            }
        }
    }

    #[test]
    fn hold_rejects_invalid_duration_unowned_motion_and_recovery_route() {
        for seconds in [0, 31, u16::MAX] {
            let (mut engine, mut output) = emote_fixture(false);
            engine.start_debug_action(request(1, DebugGameplayAction::Hold { seconds }));
            assert!(engine.debug_hold.is_none());
            assert!(output.try_recv().is_err());
        }
        let (mut engine, mut output) = emote_fixture(false);
        engine.state.authoritative.position.moving = true;
        engine.start_debug_action(request(1, DebugGameplayAction::Hold { seconds: 5 }));
        assert!(engine.debug_hold.is_none());
        assert!(output.try_recv().is_err());
        let (mut engine, mut output) = emote_fixture(true);
        engine.pending_movement.as_mut().unwrap().purpose = MovementPurpose::Escape;
        engine.start_debug_action(request(1, DebugGameplayAction::Hold { seconds: 5 }));
        assert!(engine.debug_hold.is_none());
        assert!(engine.pending_movement.is_some());
        assert!(output.try_recv().is_err());
    }

    #[test]
    fn route_replan_preserves_owned_work_destination_and_budget_without_direct_move() {
        let (engine, mut output) = emote_fixture(true);
        let (receipts_tx, mut receipts) = mpsc::channel(8);
        let mut engine = engine.with_debug_receipts(receipts_tx);
        let directory = std::env::temp_dir();
        let terrain = wow_navigation::TerrainSampler::new(&directory).unwrap();
        engine.movement_controller =
            Some(wow_navigation::MovementController::new_with_mmaps(terrain, &directory).unwrap());
        let movement = engine.pending_movement.as_mut().unwrap();
        movement.runtime.route = Some(wow_navigation::Route::direct(
            Vec3::default(),
            movement.destination.point,
        ));
        movement.runtime.waypoint = 1;
        movement.retry.route_failures = 1;
        movement.lifecycle.dispatched = Some((ActionId(99), StateRevision(7)));
        let (id, work, destination, started, budget) = (
            movement.runtime.id,
            movement.work.id,
            movement.destination,
            movement.retry.started_at,
            movement.retry.operation_budget,
        );
        engine.start_debug_action(request(1, DebugGameplayAction::ReplanRoute {}));
        let updated = engine.pending_movement.as_ref().unwrap();
        assert_eq!(
            (
                updated.runtime.id,
                updated.work.id,
                updated.destination,
                updated.retry.started_at,
                updated.retry.operation_budget
            ),
            (id, work, destination, started, budget)
        );
        assert_eq!(updated.retry.route_failures, 1);
        assert!(updated.runtime.route.is_none());
        assert_eq!(updated.runtime.waypoint, 0);
        assert!(updated.lifecycle.dispatched.is_none());
        assert!(
            output.try_recv().is_err(),
            "request only invalidates the local route; normal planner owns movement"
        );
        let receipt = receipts.try_recv().unwrap();
        assert_eq!(
            (
                receipt.status.as_str(),
                receipt.reason.as_str(),
                receipt.terminal
            ),
            (
                "replan_requested",
                "current_route_invalidated_destination_preserved",
                true
            )
        );
    }

    #[test]
    fn typed_posture_uses_same_stationary_gate_and_transport_only_receipt() {
        for posture in [DebugPosture::Sit, DebugPosture::Stand] {
            let (engine, mut output) = emote_fixture(false);
            let (receipts_tx, mut receipts) = mpsc::channel(8);
            let mut engine = engine.with_debug_receipts(receipts_tx);
            engine.start_debug_action(request(1, DebugGameplayAction::Posture { posture }));
            let WorkerToProxy::Action(action) = output.try_recv().unwrap() else {
                panic!("missing typed posture");
            };
            assert_eq!(action.command(), &GameplayCommand::Posture { posture });
            engine.debug_transport_result(action.id(), true);
            let receipt = std::iter::from_fn(|| receipts.try_recv().ok())
                .find(|receipt| receipt.terminal)
                .unwrap();
            assert_eq!(
                (receipt.status.as_str(), receipt.reason.as_str()),
                (
                    "transport_accepted",
                    "command_routed_no_gameplay_effect_confirmed"
                )
            );
        }
        let (mut moving, mut output) = emote_fixture(true);
        moving.start_debug_action(request(
            1,
            DebugGameplayAction::Posture {
                posture: DebugPosture::Sit,
            },
        ));
        assert!(moving.pending_movement.is_some());
        assert!(moving.pending_debug.is_none());
        assert!(output.try_recv().is_err());
    }

    #[test]
    fn local_emote_is_one_shot_and_receipt_only_reports_matching_transport_acceptance() {
        let (engine, mut output) = emote_fixture(false);
        let (receipts_tx, mut receipts) = mpsc::channel(16);
        let mut engine = engine.with_debug_receipts(receipts_tx);
        engine.start_debug_action(request(
            1,
            DebugGameplayAction::Emote {
                emote: DebugEmote::Wave,
            },
        ));
        let WorkerToProxy::Action(action) = output.try_recv().unwrap() else {
            panic!("missing emote action");
        };
        assert_eq!(action.origin(), PlanOrigin::Operator);
        assert_eq!(
            action.command(),
            &GameplayCommand::Emote {
                emote: DebugEmote::Wave
            }
        );
        assert!(engine.pending_debug.is_some());
        engine.debug_transport_result(ActionId(action.id().0 + 1), true);
        assert!(engine.pending_debug.is_some());
        engine.debug_transport_result(action.id(), true);
        assert!(engine.pending_debug.is_none());
        let terminal = std::iter::from_fn(|| receipts.try_recv().ok())
            .filter(|receipt| receipt.terminal)
            .collect::<Vec<_>>();
        assert_eq!(terminal.len(), 1);
        assert_eq!(terminal[0].status, "transport_accepted");
        assert_eq!(
            terminal[0].reason,
            "command_routed_no_gameplay_effect_confirmed"
        );
        engine.start_debug_action(request(
            1,
            DebugGameplayAction::Emote {
                emote: DebugEmote::Wave,
            },
        ));
        assert!(engine.pending_debug.is_none());
        assert!(
            output.try_recv().is_err(),
            "duplicate request cannot send a second emote"
        );
        let rejected = receipts.try_recv().unwrap();
        assert_eq!(rejected.status, "rejected");
        assert_eq!(rejected.reason, "duplicate_request");
    }

    #[test]
    fn debug_emote_does_not_stop_an_owned_route_or_accept_invalid_id() {
        let (mut moving, mut output) = emote_fixture(true);
        let route = moving.pending_movement.as_ref().unwrap().runtime.id;
        moving.start_debug_action(request(
            1,
            DebugGameplayAction::Emote {
                emote: DebugEmote::Cheer,
            },
        ));
        assert!(moving.pending_debug.is_none());
        assert_eq!(moving.pending_movement.as_ref().unwrap().runtime.id, route);
        assert!(
            output.try_recv().is_err(),
            "optional animation must not issue StopMovement"
        );
        let (mut idle, mut output) = emote_fixture(false);
        idle.start_debug_action(request(
            0,
            DebugGameplayAction::Emote {
                emote: DebugEmote::Bow,
            },
        ));
        assert!(idle.pending_debug.is_none());
        assert!(output.try_recv().is_err());
    }

    #[test]
    fn emote_receipt_requires_matching_current_authority_not_elapsed_time() {
        for fenced in [false, true] {
            let (engine, mut output) = emote_fixture(false);
            let (receipts_tx, mut receipts) = mpsc::channel(16);
            let mut engine = engine.with_debug_receipts(receipts_tx);
            engine.start_debug_action(request(
                1,
                DebugGameplayAction::Emote {
                    emote: DebugEmote::Salute,
                },
            ));
            let WorkerToProxy::Action(action) = output.try_recv().unwrap() else {
                panic!("missing emote action");
            };
            if fenced {
                engine.state.movement_epoch = engine.state.movement_epoch.next();
            } else {
                for _ in 0..10 {
                    engine.update_debug_action();
                    assert!(engine.pending_debug.is_some());
                }
            }
            engine.debug_transport_result(action.id(), true);
            let final_receipt = std::iter::from_fn(|| receipts.try_recv().ok())
                .find(|receipt| receipt.terminal)
                .unwrap();
            assert_eq!(
                final_receipt.status,
                if fenced {
                    "cancelled"
                } else {
                    "transport_accepted"
                }
            );
            assert!(engine.pending_debug.is_none());
            assert!(output.try_recv().is_err());
        }
    }

    #[test]
    fn rejected_emote_transport_is_terminal_and_not_retried() {
        let (engine, mut output) = emote_fixture(false);
        let (receipts_tx, mut receipts) = mpsc::channel(16);
        let mut engine = engine.with_debug_receipts(receipts_tx);
        engine.start_debug_action(request(
            1,
            DebugGameplayAction::Emote {
                emote: DebugEmote::Shrug,
            },
        ));
        let WorkerToProxy::Action(action) = output.try_recv().unwrap() else {
            panic!("missing emote action");
        };
        engine.debug_transport_result(action.id(), false);
        let final_receipt = std::iter::from_fn(|| receipts.try_recv().ok())
            .find(|receipt| receipt.terminal)
            .unwrap();
        assert_eq!(final_receipt.status, "transport_rejected");
        assert!(engine.pending_debug.is_none());
        engine.update_debug_action();
        assert!(output.try_recv().is_err());
    }

    fn vendor_fixture() -> (LaneEngine, mpsc::Receiver<WorkerToProxy>) {
        use wow_state::{
            entities::EntityKind,
            inventory::{VendorInventory, VendorOffer},
        };
        let (mut engine, output) = fixture(8, false);
        engine
            .state
            .mission
            .permissions
            .insert(PermissionSet::MAINTENANCE);
        let state = &mut engine.state.authoritative;
        state.entities.0.get_mut(&EntityId(1)).unwrap().unit_flags = Some(0);
        let vendor = EntityId(2);
        let entry = wow_infra::world_knowledge::embedded_azerothcore_catalog()
            .world()
            .vendor_services
            .iter()
            .find(|service| service.can_sell)
            .unwrap()
            .entry_id;
        state.entities.0.insert(
            vendor,
            EntityState {
                id: vendor,
                kind: EntityKind::Unit,
                position: Some(WorldPosition {
                    orientation: std::f32::consts::PI,
                    ..position(1, crate::action::spatial::NPC_FRONT_STANDOFF)
                }),
                entry,
                interactable: true,
                ..Default::default()
            },
        );
        let inv = &mut state.inventory;
        inv.money = 1_500;
        inv.money_authoritative = true;
        inv.instances_authoritative = true;
        inv.vendor = Some(vendor);
        inv.vendor_inventory = Some(VendorInventory {
            vendor,
            offers: vec![VendorOffer {
                slot: 3,
                item: 42,
                buy_count: 2,
                price_copper: 30,
                stock: Some(8),
                extended_cost: 0,
            }],
        });
        inv.item_metadata.insert(
            42,
            ItemTemplateMetadata {
                item_class: 7,
                sell_price: 5,
                ..Default::default()
            },
        );
        inv.instances.insert(
            EntityId(9),
            InventoryItemInstance {
                guid: EntityId(9),
                item: 42,
                count: 4,
                backpack_slot: 23,
            },
        );
        engine.refresh_debug_vendor_quote(Some(vendor), Instant::now());
        (engine, output)
    }

    fn vendor_buy(cap: u64) -> DebugGameplayAction {
        DebugGameplayAction::VendorBuy {
            vendor: EntityId(2),
            item: 42,
            slot: 3,
            lots: 1,
            max_total_copper: cap,
        }
    }

    fn vendor_sell(minimum: u64) -> DebugGameplayAction {
        DebugGameplayAction::VendorSell {
            vendor: EntityId(2),
            item: 42,
            item_guid: EntityId(9),
            count: 2,
            min_total_copper: minimum,
        }
    }

    fn observe_vendor_result(engine: &mut LaneEngine, observation: ProtocolObservation) {
        engine.observe_debug_action(&observation);
        reduce(&mut engine.state.authoritative, observation);
        engine.update_debug_action();
    }

    #[test]
    fn vendor_quote_receipt_requires_matching_vendor_and_never_purchases() {
        let (engine, mut output) = vendor_fixture();
        let (tx, mut receipts) = mpsc::channel(8);
        let mut engine = engine.with_debug_receipts(tx);
        assert!(engine.diagnostics.is_none());
        engine.state.authoritative.inventory.vendor = None;
        let quote = DebugGameplayAction::VendorList {
            vendor: EntityId(2),
        };
        engine.start_debug_action(request(1, quote));
        let WorkerToProxy::Action(action) = output.try_recv().unwrap() else {
            panic!("missing list")
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::VendorList {
                vendor: EntityId(2)
            }
        );
        engine.debug_transport_result(action.id(), true);
        assert!(engine.pending_debug.is_some());
        engine.observe_debug_action(&ProtocolObservation::VendorInventory {
            vendor: EntityId(3),
            offers: Vec::new(),
        });
        assert!(engine.pending_debug.is_some());
        engine.observe_debug_action(&ProtocolObservation::VendorInventory {
            vendor: EntityId(2),
            offers: Vec::new(),
        });
        assert!(engine.pending_debug.is_none());
        assert!(output.try_recv().is_err());
        let terminal = std::iter::from_fn(|| receipts.try_recv().ok())
            .filter(|receipt| receipt.terminal)
            .collect::<Vec<_>>();
        assert_eq!(terminal.len(), 1);
        assert_eq!(terminal[0].request_id, 1);
        assert_eq!(terminal[0].status, "vendor_quote_observed");
        assert_eq!(
            terminal[0].vendor_quote.as_ref().unwrap().vendor,
            EntityId(2)
        );
    }

    #[tokio::test]
    async fn debug_vendor_trade_requires_quote_after_leaving_interaction_distance() {
        let (mut engine, mut out) = vendor_fixture();
        let initial = engine.state.authoritative.position.player.unwrap();
        let far = WorldPosition {
            point: Vec3::new(50., 0., 0.),
            ..initial
        };
        for position in [far, initial] {
            assert!(
                engine
                    .handle(LaneMessage::Observation(
                        ProtocolObservation::PlayerPosition {
                            position,
                            moving: false,
                            flags: 0,
                            client_time: 0
                        }
                    ))
                    .await
            );
        }
        engine.start_debug_action(request(1, vendor_buy(30)));
        assert!(
            out.try_recv().is_err(),
            "returning cannot revive an old quote"
        );
        let vendor = EntityId(2);
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::VendorInventory {
                        vendor,
                        offers: engine
                            .state
                            .authoritative
                            .inventory
                            .vendor_inventory
                            .as_ref()
                            .unwrap()
                            .offers
                            .clone(),
                    }
                ))
                .await
        );
        engine.start_debug_action(request(2, vendor_buy(30)));
        assert!(matches!(out.try_recv(), Ok(WorkerToProxy::Action(action))
            if matches!(action.command(), GameplayCommand::VendorBuy { .. })));
    }

    #[test]
    fn debug_vendor_buy_needs_matching_stock_copper_and_backpack_result() {
        let (mut engine, mut output) = vendor_fixture();
        engine.state.authoritative.inventory.money = 29;
        engine.start_debug_action(request(3, vendor_buy(30)));
        assert!(output.try_recv().is_err(), "insufficient copper cannot buy");
        engine.state.authoritative.inventory.money = 192;
        engine.start_debug_action(request(1, vendor_buy(29)));
        assert!(output.try_recv().is_err());
        engine.start_debug_action(request(2, vendor_buy(30)));
        let WorkerToProxy::Action(action) = output.try_recv().unwrap() else {
            panic!("missing buy")
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::VendorBuy {
                vendor: EntityId(2),
                item: 42,
                slot: 3,
                count: 1
            }
        );
        assert_eq!(action.origin(), PlanOrigin::Operator);
        engine.debug_transport_result(action.id(), true);
        assert!(
            engine.pending_debug.is_some(),
            "transport is not confirmation"
        );
        observe_vendor_result(&mut engine, ProtocolObservation::Money { copper: 162 });
        assert!(engine.pending_debug.is_some());
        let mut item = engine.state.authoritative.inventory.instances[&EntityId(9)].clone();
        item.count += 2;
        observe_vendor_result(
            &mut engine,
            ProtocolObservation::InventoryInstances { items: vec![item] },
        );
        assert!(engine.pending_debug.is_none());
        assert!(output.try_recv().is_err(), "one command only");
    }

    #[test]
    fn debug_vendor_sale_guards_stack_and_quest_items_then_requires_matching_gain() {
        let (mut engine, mut output) = vendor_fixture();
        engine.start_debug_action(request(1, vendor_sell(11)));
        assert!(output.try_recv().is_err());
        engine
            .state
            .authoritative
            .quests
            .active
            .insert(71, Default::default());
        engine.start_debug_action(request(2, vendor_sell(10)));
        assert!(output.try_recv().is_err(), "unhydrated quest is protected");
        engine.state.authoritative.quests.active.clear();
        engine
            .state
            .authoritative
            .inventory
            .item_metadata
            .get_mut(&42)
            .unwrap()
            .item_class = 2;
        engine.start_debug_action(request(3, vendor_sell(10)));
        assert!(output.try_recv().is_err(), "gear is protected");
        engine
            .state
            .authoritative
            .inventory
            .item_metadata
            .get_mut(&42)
            .unwrap()
            .item_class = 7;
        engine.start_debug_action(request(4, vendor_sell(10)));
        let WorkerToProxy::Action(action) = output.try_recv().unwrap() else {
            panic!("missing sale")
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::VendorSell {
                vendor: EntityId(2),
                item: 42,
                item_guid: EntityId(9),
                count: 2
            }
        );
        assert_eq!(action.origin(), PlanOrigin::Operator);
        assert!(!PlanOrigin::Llm.permits(action.command()));
        engine.debug_transport_result(action.id(), true);
        let mut item = engine.state.authoritative.inventory.instances[&EntityId(9)].clone();
        item.count -= 2;
        observe_vendor_result(
            &mut engine,
            ProtocolObservation::InventoryInstances { items: vec![item] },
        );
        assert!(engine.pending_debug.is_some());
        observe_vendor_result(&mut engine, ProtocolObservation::Money { copper: 1_510 });
        assert!(engine.pending_debug.is_none());
        assert!(output.try_recv().is_err(), "one command only");
    }

    fn debug_processing_send_fixture(
        moving: bool,
    ) -> (
        LaneEngine,
        mpsc::Receiver<WorkerToProxy>,
        DebugGameplayRequest,
    ) {
        use wow_domain::gathering::ProfessionProcess;
        let (mut engine, out) = fixture(4, moving);
        let state = &mut engine.state.authoritative;
        state.position.moving = false;
        let player = state.entities.0.get_mut(&EntityId(1)).unwrap();
        player.unit_flags = Some(0);
        player.mount_display_id = Some(0);
        player.shapeshift_form = Some(0);
        state.professions.known = true;
        state.professions.skills.insert(773, (75, 75));
        state.capabilities.spells.insert(51005);
        state.inventory.instances_authoritative = true;
        state.inventory.items.insert(2447, 7);
        let guid = EntityId(21);
        state.inventory.instances.insert(
            guid,
            InventoryItemInstance {
                item: 2447,
                guid,
                backpack_slot: 23,
                count: 7,
            },
        );
        let command = request(
            1,
            DebugGameplayAction::ProcessProfessionItem {
                operation: ProfessionProcess::Milling,
                item: 2447,
                item_guid: guid,
                backpack_slot: 23,
                stack_count: 7,
            },
        );
        (engine, out, command)
    }

    fn loot_queue_bind_debug_fixture(moving: bool) {
        let (mut engine, mut out, command) = debug_processing_send_fixture(moving);
        let guid = EntityId(21);
        engine.start_debug_action(command);
        let WorkerToProxy::Action(mut action) = out.try_recv().expect("debug actual queue") else {
            panic!("expected action");
        };
        if moving {
            assert_eq!(action.command(), &GameplayCommand::StopMovement);
            assert!(
                engine.loot_admission_intents.is_empty(),
                "stop is not a loot intent"
            );
            engine.debug_transport_result(action.id(), true);
            let WorkerToProxy::Action(next) =
                out.try_recv().expect("reserved actual debug loot command")
            else {
                panic!("expected action");
            };
            action = next;
        }
        assert!(matches!(
            action.command(),
            GameplayCommand::ProcessProfessionItem { .. }
        ));
        let intent = engine
            .loot_admission_intents
            .back()
            .expect("actual debug Sent must register loot intent");
        assert_eq!(intent.action, action.id());
        assert_eq!(intent.target, guid);
        assert_eq!(
            intent.kind,
            wow_control_proto::PhysicalLootKind::Processing { loot_type: 8 }
        );
        assert_eq!(intent.stamp, action.stamp());
        assert!(intent.binding.is_none());
    }

    #[test]
    fn loot_queue_bind_worker_debug_immediate_actual_send() {
        loot_queue_bind_debug_fixture(false);
    }

    #[test]
    fn loot_queue_bind_worker_debug_reserved_send_after_stop_only_records_actual_command() {
        loot_queue_bind_debug_fixture(true);
    }

    fn debug_physical_occupied(revision: u64) -> wow_control_proto::LootPhysicalSnapshot {
        wow_control_proto::LootPhysicalSnapshot {
            account: wow_domain::AccountId(1),
            lane: LaneId(1),
            worker: WorkerGeneration(3),
            revision,
            writer: 1,
            active: true,
            lease: Some(wow_control_proto::PhysicalLootLease {
                target: EntityId(42),
                kind: wow_control_proto::PhysicalLootKind::Direct,
                action: Some(ActionId(91)),
                sequence: Some(1),
                action_worker: Some(WorkerGeneration(3)),
                owner: OwnershipGeneration::ZERO,
                epoch: MovementEpoch::ZERO,
                world: 8,
                response_seen: true,
                opened: true,
                release_written: false,
                release_ambiguous: false,
                quarantined: true,
                authority_retired: false,
                manual_ambiguous: false,
            }),
        }
    }

    fn assert_initial_debug_processing_physically_blocked(
        snapshot: Option<wow_control_proto::LootPhysicalSnapshot>,
        moving: bool,
    ) {
        let (mut engine, mut out, command) = debug_processing_send_fixture(moving);
        if let Some(snapshot) = snapshot {
            engine.observe_physical_loot(snapshot);
        } else {
            engine.physical_loot_snapshot = None;
        }
        let prior_route = engine
            .pending_movement
            .as_ref()
            .map(|route| route.runtime.id);
        let next_action = engine.next_action;
        engine.start_debug_action(command);
        assert!(
            out.try_recv().is_err(),
            "blocked processing cannot queue a primary or stop"
        );
        assert!(engine.pending_debug.is_none() && engine.loot_admission_intents.is_empty());
        assert_eq!(
            engine
                .pending_movement
                .as_ref()
                .map(|route| route.runtime.id),
            prior_route
        );
        assert_eq!(engine.next_action, next_action);
        assert!(engine.loot_retry_after.is_empty());
    }

    #[test]
    fn debug_physical_gate_occupied_direct_prevents_actual_processing_send() {
        assert_initial_debug_processing_physically_blocked(Some(debug_physical_occupied(2)), false);
    }

    #[test]
    fn debug_physical_gate_unknown_prevents_actual_processing_send() {
        assert_initial_debug_processing_physically_blocked(None, false);
    }

    #[test]
    fn debug_physical_gate_ended_writer_prevents_actual_processing_send() {
        assert_initial_debug_processing_physically_blocked(
            Some(wow_control_proto::LootPhysicalSnapshot {
                active: false,
                lease: None,
                ..debug_physical_occupied(2)
            }),
            false,
        );
    }

    #[test]
    fn debug_physical_gate_initial_block_preserves_owned_route_without_stop() {
        assert_initial_debug_processing_physically_blocked(Some(debug_physical_occupied(2)), true);
    }

    #[test]
    fn debug_physical_gate_new_block_after_queued_stop_drops_reserved_primary() {
        let (mut engine, mut out, command) = debug_processing_send_fixture(true);
        assert!(engine.pending_movement.is_some());
        engine.start_debug_action(command);
        let WorkerToProxy::Action(stop) = out
            .try_recv()
            .expect("initial allowed debug request queues existing stop")
        else {
            panic!("expected stop");
        };
        assert_eq!(stop.command(), &GameplayCommand::StopMovement);
        assert!(engine.pending_debug.is_some());
        assert!(engine.loot_admission_intents.is_empty());
        let reserved_capacity = engine.proxy.capacity();
        engine.observe_physical_loot(debug_physical_occupied(2));
        // Exercise existing correlated callback only; this is not new stop
        // confirmation or authoritative movement evidence.
        engine.debug_transport_result(stop.id(), true);
        assert!(
            out.try_recv().is_err(),
            "latest physical state must reject reserved processing"
        );
        assert!(engine.pending_debug.is_none() && engine.loot_admission_intents.is_empty());
        assert_eq!(
            engine.proxy.capacity(),
            reserved_capacity + 1,
            "terminal revalidation returns the reserved primary permit"
        );
        assert!(engine.loot_retry_after.is_empty());
        engine.debug_transport_result(stop.id(), true);
        assert!(
            out.try_recv().is_err(),
            "duplicate old stop result cannot replay processing"
        );
    }

    #[test]
    fn debug_physical_gate_unrelated_cast_remains_available() {
        let (mut engine, mut out) = fixture(4, false);
        engine.observe_physical_loot(debug_physical_occupied(2));
        engine.start_debug_action(request(1, DebugGameplayAction::CastSelf { spell: 7 }));
        assert!(
            matches!(out.try_recv(),Ok(WorkerToProxy::Action(action)) if matches!(action.command(),GameplayCommand::Cast {spell:7,..}))
        );
        assert!(engine.pending_debug.is_some());
        assert!(engine.loot_admission_intents.is_empty());
    }

    #[test]
    fn debug_processing_uses_exact_stock_cast_and_needs_its_loot_and_consumption() {
        use wow_domain::gathering::ProfessionProcess;
        use wow_state::LootOwnership;
        let (mut engine, mut out) = fixture(4, false);
        let state = &mut engine.state.authoritative;
        let player = state.entities.0.get_mut(&EntityId(1)).unwrap();
        player.unit_flags = Some(0);
        player.mount_display_id = Some(0);
        player.shapeshift_form = Some(0);
        state.professions.known = true;
        state.professions.skills.insert(773, (75, 75));
        state.capabilities.spells.insert(51005);
        state.inventory.instances_authoritative = true;
        state.inventory.items.insert(2447, 7);
        let guid = EntityId(21);
        state.inventory.instances.insert(
            guid,
            InventoryItemInstance {
                item: 2447,
                guid,
                backpack_slot: 23,
                count: 7,
            },
        );
        let request_action = |stack_count| DebugGameplayAction::ProcessProfessionItem {
            operation: ProfessionProcess::Milling,
            item: 2447,
            item_guid: guid,
            backpack_slot: 23,
            stack_count,
        };
        engine.start_debug_action(request(1, request_action(5)));
        assert!(
            out.try_recv().is_err(),
            "stale stack count must be rejected"
        );
        engine.start_debug_action(request(2, request_action(7)));
        let WorkerToProxy::Action(action) = out.try_recv().unwrap() else {
            panic!("processing should send one typed cast")
        };
        assert_eq!(action.origin(), PlanOrigin::Operator);
        assert!(
            matches!(action.command(), GameplayCommand::ProcessProfessionItem { operation: ProfessionProcess::Milling, selection } if selection.item_guid == guid)
        );
        engine.observe_debug_action(&ProtocolObservation::CastFinished {
            caster: EntityId(1),
            spell: 51005,
        });
        engine.update_debug_action();
        assert!(
            engine.pending_debug.is_some(),
            "cast completion alone does not prove processing"
        );
        engine.observe_debug_action(&ProtocolObservation::LootOpened {
            target: guid,
            ownership: LootOwnership::Bot,
        });
        engine.observe_debug_action(&ProtocolObservation::LootClosed {
            ownership: LootOwnership::Bot,
        });
        engine.update_debug_action();
        assert!(
            engine.pending_debug.is_some(),
            "loot alone does not prove input consumed"
        );
        let inventory = &mut engine.state.authoritative.inventory;
        inventory.instances.get_mut(&guid).unwrap().count = 2;
        inventory.items.insert(2447, 2);
        engine.update_debug_action();
        assert!(engine.pending_debug.is_none());
        assert!(
            out.try_recv().is_err(),
            "debug processing must not repeat automatically"
        );
    }

    #[test]
    fn debug_profession_installs_only_in_a_calm_owned_session_and_sends_no_gameplay() {
        let (mut engine, mut output) = fixture(4, false);
        let action = DebugGameplayAction::GatherProfession {
            profession: DebugGatherProfession::Mining,
            resource: Some("Copper Vein".into()),
        };
        engine.start_debug_action(request(1, action.clone()));
        assert_eq!(engine.state.mission.intent, MissionIntent::Quest);
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .unit_flags = Some(0);
        engine.state.pause.insert(PauseReasons::PLAYER_CONTROL);
        engine.start_debug_action(request(2, action.clone()));
        assert_eq!(engine.state.mission.intent, MissionIntent::Quest);
        engine.state.pause.remove(PauseReasons::PLAYER_CONTROL);
        engine.start_debug_action(request(3, action));
        assert_eq!(
            engine.state.mission,
            Mission::gather(MissionId(3), "Copper Vein")
        );
        assert!(engine.pending_debug.is_none());
        assert!(output.try_recv().is_err());
    }

    #[test]
    fn pet_follow_debug_uses_the_current_owned_pet_and_confirms_only_transport() {
        use wow_state::entities::EntityKind;

        let (engine, mut output) = fixture(4, false);
        let (receipt_tx, mut receipts) = mpsc::channel(16);
        let mut engine = engine.with_debug_receipts(receipt_tx);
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
        while receipts.try_recv().is_ok() {}

        engine.start_debug_action(request(3, DebugGameplayAction::PetFollow { pet }));
        let WorkerToProxy::Action(follow) = output.try_recv().unwrap() else {
            panic!("missing second action");
        };
        engine.state.ownership = engine.state.ownership.next();
        engine.debug_transport_result(follow.id(), true);
        let terminal = std::iter::from_fn(|| receipts.try_recv().ok())
            .find(|receipt| receipt.terminal)
            .unwrap();
        assert_eq!(terminal.status, "cancelled");
        assert_eq!(terminal.reason, "lane_authority_changed");
        assert!(engine.pending_debug.is_none());
        assert!(output.try_recv().is_err());
    }

    #[test]
    fn permanent_enchant_debug_waits_for_cast_go_and_exact_owned_item_effect() {
        let (mut engine, mut output) = fixture(4, false);
        let guid = EntityId(25);
        let other = EntityId(28);
        let spell = 7420;
        let state = &mut engine.state.authoritative;
        let player = state.entities.0.get_mut(&EntityId(1)).unwrap();
        player.unit_flags = Some(0);
        player.mount_display_id = Some(0);
        player.shapeshift_form = Some(0);
        state.capabilities.spells.insert(spell);
        state.professions.known = true;
        state.professions.skills.insert(333, (15, 75));
        state.inventory.instances_authoritative = true;
        state.inventory.item_metadata.insert(
            123,
            ItemTemplateMetadata {
                item_class: 4,
                subclass: 1,
                inventory_type: 5,
                ..Default::default()
            },
        );
        for (guid, item, slot) in [
            (guid, 123, 23),
            (EntityId(26), 10940, 24),
            (EntityId(27), 6218, 25),
            (other, 123, 26),
        ] {
            state.inventory.instances.insert(
                guid,
                InventoryItemInstance {
                    guid,
                    item,
                    backpack_slot: slot,
                    count: 1,
                },
            );
        }
        state
            .inventory
            .owned_item_permanent_enchants
            .insert(guid, 0);
        engine
            .state
            .mission
            .permissions
            .insert(PermissionSet::MAINTENANCE);
        engine.start_debug_action(request(
            1,
            DebugGameplayAction::EnchantEquipment {
                spell,
                item_guid: guid,
                expected_current_enchant: 0,
            },
        ));
        let WorkerToProxy::Action(cast) = output.try_recv().unwrap() else {
            panic!("missing typed permanent enchant");
        };
        assert_eq!(
            cast.command(),
            &GameplayCommand::EnchantEquipment {
                spell,
                item_guid: guid,
                expected_current_enchant: 0
            }
        );
        engine.debug_transport_result(cast.id(), true);
        let set_effect = |engine: &mut LaneEngine, item, enchant| {
            engine
                .state
                .authoritative
                .inventory
                .owned_item_permanent_enchants
                .insert(item, enchant);
            engine.update_debug_action();
        };
        set_effect(&mut engine, guid, 41);
        assert!(
            engine.pending_debug.is_some(),
            "effect alone is insufficient"
        );
        set_effect(&mut engine, guid, 0);
        engine.observe_debug_action(&ProtocolObservation::CastFinished {
            caster: EntityId(1),
            spell,
        });
        engine.update_debug_action();
        assert!(
            engine.pending_debug.is_some(),
            "spell-go alone is insufficient"
        );
        set_effect(&mut engine, other, 41);
        set_effect(&mut engine, guid, 42);
        assert!(
            engine.pending_debug.is_some(),
            "effect must match the GUID and enchant ID"
        );
        set_effect(&mut engine, guid, 41);
        assert!(engine.pending_debug.is_none());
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
        engine.start_debug_action(request(0, DebugGameplayAction::CastSelf { spell: 7 }));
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
    fn expired_or_unbounded_requests_do_not_stop_an_owned_route() {
        for expiry in [0, u64::MAX] {
            let (engine, mut output) = fixture(2, true);
            let (tx, mut receipts) = mpsc::channel(8);
            let mut engine = engine.with_debug_receipts(tx);
            let mut req = request(1, DebugGameplayAction::CastSelf { spell: 7 });
            req.expires_unix_ms = expiry;
            engine.start_debug_action(req);
            assert!(engine.pending_movement.is_some());
            assert!(engine.pending_debug.is_none());
            assert!(output.try_recv().is_err());
            assert_eq!(
                receipts.try_recv().unwrap().reason,
                "invalid_or_expired_request"
            );
        }
    }

    #[test]
    fn old_quote_from_same_visible_vendor_cannot_authorize_trade() {
        let (mut engine, mut output) = vendor_fixture();
        engine.debug_vendor_quote = Some((EntityId(2), Instant::now() - VENDOR_QUOTE_TTL));
        engine.start_debug_action(request(1, vendor_buy(30)));
        assert!(output.try_recv().is_err());
        assert!(engine.pending_debug.is_none());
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
    fn stale_or_expired_stop_ack_cannot_release_a_pending_debug_action() {
        for case in [
            "mission",
            "permission",
            "worker",
            "ownership",
            "movement",
            "pause",
            "world transfer",
            "command expired",
        ] {
            let (engine, mut output) = fixture(4, true);
            let (receipt_tx, mut receipts) = mpsc::channel(16);
            let mut engine = engine.with_debug_receipts(receipt_tx);
            engine.start_debug_action(request(1, DebugGameplayAction::CastSelf { spell: 7 }));
            let WorkerToProxy::Action(stop) = output.try_recv().unwrap() else {
                panic!("missing stop precondition");
            };
            assert_eq!(stop.command(), &GameplayCommand::StopMovement);
            assert!(
                engine
                    .pending_debug
                    .as_ref()
                    .unwrap()
                    .awaiting_stop
                    .is_some()
            );
            match case {
                "mission" => engine.state.mission_revision = engine.state.mission_revision.next(),
                "permission" => {
                    engine.state.permission_revision = engine.state.permission_revision.next()
                }
                "worker" => engine.state.worker = engine.state.worker.next(),
                "ownership" => engine.state.ownership = engine.state.ownership.next(),
                "movement" => engine.state.movement_epoch = engine.state.movement_epoch.next(),
                "pause" => engine.state.pause.insert(PauseReasons::PLAYER_CONTROL),
                "world transfer" => engine.world_transfer_held = true,
                "command expired" => {
                    engine
                        .pending_debug
                        .as_mut()
                        .unwrap()
                        .awaiting_stop
                        .as_mut()
                        .unwrap()
                        .request
                        .expires_unix_ms = 0;
                }
                _ => unreachable!(),
            }
            engine.debug_transport_result(stop.id(), true);
            let terminal = std::iter::from_fn(|| receipts.try_recv().ok())
                .find(|receipt| receipt.terminal)
                .unwrap();
            assert_eq!(terminal.status, "cancelled", "{case}");
            assert!(engine.pending_debug.is_none(), "{case}");
            assert!(
                matches!(output.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
                "{case}"
            );
        }
    }

    #[test]
    fn duplicate_transport_results_and_cancelled_receipts_cannot_change_pending_debug() {
        let (engine, mut output) = fixture(4, false);
        let (receipt_tx, mut receipts) = mpsc::channel(16);
        let mut engine = engine.with_debug_receipts(receipt_tx);
        engine.start_debug_action(request(1, DebugGameplayAction::CastSelf { spell: 7 }));
        let WorkerToProxy::Action(first) = output.try_recv().unwrap() else {
            panic!("missing first action");
        };
        while receipts.try_recv().is_ok() {}
        engine.debug_transport_result(first.id(), true);
        let accepted = receipts.try_recv().unwrap();
        assert_eq!(accepted.status, "dispatched");
        assert!(!accepted.terminal);
        for duplicate in [true, false] {
            engine.debug_transport_result(first.id(), duplicate);
            assert_eq!(engine.pending_debug.as_ref().unwrap().action_id, first.id());
            assert!(engine.pending_debug.as_ref().unwrap().transport_accepted);
            assert!(receipts.try_recv().is_err());
        }
        engine.finish_debug_action("cancelled", "synthetic_cancel");
        let terminal = receipts.try_recv().unwrap();
        assert!(terminal.terminal);
        assert_eq!(terminal.request_id, 1);
        engine.start_debug_action(request(2, DebugGameplayAction::CastSelf { spell: 7 }));
        let WorkerToProxy::Action(second) = output.try_recv().unwrap() else {
            panic!("missing second action");
        };
        assert_ne!(first.id(), second.id());
        while receipts.try_recv().is_ok() {}
        for late in [true, false] {
            engine.debug_transport_result(first.id(), late);
            let pending = engine.pending_debug.as_ref().unwrap();
            assert_eq!(pending.action_id, second.id());
            assert!(!pending.transport_accepted);
            assert!(receipts.try_recv().is_err());
        }
        assert!(matches!(
            output.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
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
    async fn scheduler_defers_conflicting_debug_action_but_allows_independent_queries() {
        let (mut engine, mut output) = fixture(4, false);
        engine.start_debug_action(request(1, DebugGameplayAction::CastSelf { spell: 7 }));
        assert!(output.try_recv().is_ok());
        assert!(engine.tick_mission().await);
        while let Ok(message) = output.try_recv() {
            assert!(matches!(message, WorkerToProxy::Action(action)
                if matches!(action.command(), GameplayCommand::QueryQuestGivers |
                    GameplayCommand::QueryQuest { .. } | GameplayCommand::QueryItem { .. })));
        }
        assert!(
            engine
                .propose_command(
                    GameplayCommand::Cast {
                        spell: 7,
                        target: Some(EntityId(1)),
                    },
                    false
                )
                .await
        );
        assert!(
            output.try_recv().is_err(),
            "same spell cannot overtake its debug receipt"
        );
        assert!(
            engine
                .propose_command(GameplayCommand::QueryItem { item: 42 }, false)
                .await
        );
        assert!(
            matches!(output.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &GameplayCommand::QueryItem { item: 42 })
        );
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

    fn dispatched_item(arrival: WorldPosition) -> (LaneEngine, mpsc::Receiver<WorkerToProxy>) {
        let (mut engine, mut output) = fixture(4, false);
        let action = DebugGameplayAction::UseBackpackItem {
            item: 3,
            item_guid: EntityId(8),
            backpack_slot: 2,
            channel_spell: 7,
            arrival,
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
        assert!(
            engine.debug_action_blocks_movement(),
            "pending teleport item owns its physical movement"
        );
        (engine, output)
    }

    #[tokio::test]
    async fn same_map_item_requires_fenced_position_and_restored_control() {
        for (destination, generation, expected) in [
            (Some(10.), 0, "arrival_observed"),
            (Some(40.), 0, "cancelled"),
            (None, 0, "cancelled"),
            (Some(10.), 1, "cancelled"),
        ] {
            let (mut engine, _transport) = dispatched_item(position(1, 10.));
            let (tx, mut rx) = mpsc::channel(8);
            engine.debug_receipts = Some(tx);
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::CastFinished {
                        caster: EntityId(1),
                        spell: 7,
                    },
                ))
                .await;
            assert!(!rx.try_recv().unwrap().terminal);
            let ownership = |bot_allowed| LaneMessage::Ownership {
                generation: OwnershipGeneration(generation),
                movement: MovementEpoch(1),
                bot_allowed,
                world_transfer_held: false,
            };
            engine.handle(ownership(false)).await;
            if generation == 0 {
                assert!(engine.pending_debug.is_some());
                engine.tick_mission().await;
                if let Some(destination) = destination {
                    engine
                        .handle(LaneMessage::Observation(
                            ProtocolObservation::PlayerPosition {
                                position: position(1, destination),
                                moving: false,
                                flags: 0,
                                client_time: 1,
                            },
                        ))
                        .await;
                }
                if expected == "arrival_observed" {
                    assert!(rx.try_recv().is_err());
                }
                engine.handle(ownership(true)).await;
            }
            let receipt = rx.try_recv().unwrap();
            assert!(receipt.terminal);
            assert_eq!(receipt.status, expected);
            assert!(engine.pending_debug.is_none());
        }
    }

    #[tokio::test]
    async fn old_spell_go_cannot_attribute_a_later_near_transfer_to_the_item() {
        let (mut engine, _transport) = dispatched_item(position(1, 10.));
        let (tx, mut rx) = mpsc::channel(8);
        engine.debug_receipts = Some(tx);
        engine.pending_debug.as_mut().unwrap().observations.go_at =
            Some(Instant::now() - NEAR_TRANSFER_WINDOW);
        engine
            .handle(LaneMessage::Ownership {
                generation: OwnershipGeneration(0),
                movement: MovementEpoch(1),
                bot_allowed: false,
                world_transfer_held: false,
            })
            .await;
        let receipt = rx.try_recv().unwrap();
        assert!(receipt.terminal);
        assert_eq!(receipt.status, "cancelled");
        assert!(engine.pending_debug.is_none());
    }

    #[test]
    fn item_requires_proven_identity_and_predicted_movement_cannot_confirm_arrival() {
        let (mut engine, _transport) = dispatched_item(position(2, 10.));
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
