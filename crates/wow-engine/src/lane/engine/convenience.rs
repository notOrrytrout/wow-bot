//! Optional, bounded service conveniences. Remembered locations are hints only;
//! live object/item authority is checked again before every interaction.
use super::*;
use wow_policy::travel;

const MAILBOX_RADIUS: f32 = 250.0;

#[derive(Clone, Copy, PartialEq)]
struct BindAttempt {
    player: u64,
    innkeeper: EntityId,
    previous_home: WorldPosition,
}

#[derive(Clone, Copy, PartialEq)]
struct HearthAttempt {
    player: u64,
    home: WorldPosition,
    item: EntityId,
    cooldown: Option<u64>,
}

#[derive(Clone, Copy, PartialEq)]
struct MailboxAttempt {
    player: u64,
    destination: WorldPosition,
    mailbox_generation: u64,
    new_mail: bool,
    free_slots: Option<u16>,
}

#[derive(Default)]
pub(super) struct ConvenienceState {
    pub(super) remembered_mailboxes: BTreeMap<u32, (WorldPosition, Instant)>,
    mailbox_attempt: Option<MailboxAttempt>,
    bind_attempt: Option<BindAttempt>,
    bind_pending: Option<(ActionId, BindAttempt)>,
    hearth_attempt: Option<HearthAttempt>,
    hearth_pending: Option<(ActionId, HearthAttempt)>,
}

impl ConvenienceState {
    pub(super) fn observe(&mut self, observation: &ProtocolObservation) {
        match observation {
            ProtocolObservation::HomebindObserved { .. } => self.bind_pending = None,
            ProtocolObservation::CastFailed { spell, .. }
                if *spell == travel::HEARTHSTONE_SPELL =>
            {
                self.hearth_pending = None;
            }
            ProtocolObservation::WorldChanged { .. }
            | ProtocolObservation::EnteredWorld { .. }
            | ProtocolObservation::LeftWorld => {
                // Explicit world/session retirement is not a successful arrival.
                self.hearth_pending = None;
                self.bind_pending = None;
            }
            ProtocolObservation::NewMailObserved => self.mailbox_attempt = None,
            _ => {}
        }
    }

    pub(super) fn transport_rejected(&mut self, action: ActionId) {
        if self.hearth_pending.is_some_and(|(id, _)| id == action) {
            self.hearth_pending = None;
        }
        if self.bind_pending.is_some_and(|(id, _)| id == action) {
            self.bind_pending = None;
        }
    }
}

impl LaneEngine {
    pub(super) fn observe_service_memory(&mut self, id: EntityId, now: Instant) {
        if let Some(entity) = self.state.authoritative.entities.0.get(&id)
            && crate::trusted::is_mailbox(entity)
            && let Some(position) = entity.position.filter(|p| p.point.is_finite())
        {
            self.convenience
                .remembered_mailboxes
                .insert(position.map, (position, now));
        }
    }

    pub(super) fn optional_service_safe(&self, snapshot: &Snapshot) -> bool {
        !matches!(
            self.state.mission.intent,
            MissionIntent::Party { .. }
                | MissionIntent::Raid { .. }
                | MissionIntent::Battleground { .. }
        ) && self
            .state
            .mission
            .permissions
            .contains(PermissionSet::MAINTENANCE | PermissionSet::MOVE)
            && self.pending_quest_action.is_none()
            && self.pending_accept.is_none()
            && self.pending_turn_in.is_none()
            && self.pending_giver_interaction.is_none()
            && self.pending_quest_transport.is_none()
            && self.post_combat_loot.is_empty()
            && !self.loot_lifecycle.blocks_open(&snapshot.state.inventory)
            && self.pending_debug.is_none()
            && travel::service_travel_safe(snapshot, Millis::wall_clock_now().0)
    }

    pub(super) async fn tick_inn_bind(
        &mut self,
        snapshot: &Snapshot,
        _now: Instant,
    ) -> Option<bool> {
        if !self.runtime_tuning.maintenance.auto_bind_inn_enabled
            || !self.optional_service_safe(snapshot)
            || self.convenience.bind_pending.is_some()
        {
            return None;
        }
        let innkeeper = travel::nearby_bind_inn(snapshot, Millis::wall_clock_now().0)?;
        let attempt = BindAttempt {
            player: snapshot.state.session.character_guid?,
            innkeeper,
            previous_home: snapshot.state.session.homebind?,
        };
        if self.convenience.bind_attempt == Some(attempt) {
            return None;
        }
        let action = ActionId(self.next_action);
        self.last_dispatch = DispatchOutcome::Rejected;
        let running = self
            .propose_command(GameplayCommand::BindInn { innkeeper }, false)
            .await;
        self.convenience.bind_attempt = Some(attempt);
        if self.last_dispatch == DispatchOutcome::Sent {
            self.convenience.bind_pending = Some((action, attempt));
        }
        (!running || self.last_dispatch == DispatchOutcome::Sent).then_some(running)
    }

    fn mail_needs_attention(snapshot: &Snapshot) -> bool {
        let inventory = &snapshot.state.inventory;
        snapshot.state.session.new_mail
            || (inventory.mailbox.authoritative
                && inventory.mailbox.mails.values().any(|mail| {
                    mail.cod_copper == Some(0)
                        && (mail.money > 0
                            || (inventory.free_slots_authoritative
                                && inventory.free_slots > 0
                                && !mail.attachments.is_empty()))
                }))
    }

    pub(super) fn mailbox_travel_allowed(&self, snapshot: &Snapshot) -> bool {
        self.runtime_tuning.maintenance.auto_mailbox_travel_enabled
            && self.optional_service_safe(snapshot)
            && self
                .state
                .mission
                .permissions
                .contains(PermissionSet::ECONOMY | PermissionSet::ASSET_TRANSFER)
            && Self::mail_needs_attention(snapshot)
            && snapshot.state.position.player.is_some_and(|position| {
                !wow_policy::maintenance::nearby_quest_offer(snapshot, position)
            })
    }

    /// Reconcile observed arrival without keeping scheduler ownership. A
    /// pending Hearthstone cannot be used again until actual result evidence.
    pub(super) fn waiting_for_hearth(&mut self, snapshot: &Snapshot, _now: Instant) -> bool {
        if let Some((_, pending)) = self.convenience.hearth_pending
            && snapshot.state.session.character_guid == Some(pending.player)
            && snapshot.state.position.provenance.is_server()
            && snapshot.state.position.player.is_some_and(|p| {
                p.map == pending.home.map && p.point.distance(pending.home.point) <= 15.0
            })
        {
            self.convenience.hearth_pending = None;
        }
        false // Semantic work defers immediately; physical receipt is retained.
    }

    pub(super) async fn try_service_hearth(
        &mut self,
        snapshot: &Snapshot,
        destination: WorldPosition,
        _now: Instant,
    ) -> Option<bool> {
        if !self.runtime_tuning.maintenance.auto_hearthstone_enabled
            || !self.optional_service_safe(snapshot)
            || self.convenience.hearth_pending.is_some()
        {
            return None;
        }
        let command =
            travel::hearthstone_for_service(snapshot, destination, Millis::wall_clock_now().0)?;
        let GameplayCommand::UseItemInstance { item_guid, .. } = &command else {
            return None;
        };
        let attempt = HearthAttempt {
            player: snapshot.state.session.character_guid?,
            home: snapshot.state.session.homebind?,
            item: *item_guid,
            cooldown: snapshot
                .state
                .capabilities
                .spell_cooldowns
                .get(&travel::HEARTHSTONE_SPELL)
                .copied(),
        };
        if self.convenience.hearth_attempt == Some(attempt) {
            return None;
        }
        let action = ActionId(self.next_action);
        self.last_dispatch = DispatchOutcome::Rejected;
        let running = self.propose_command(command, false).await;
        self.convenience.hearth_attempt = Some(attempt);
        if self.last_dispatch == DispatchOutcome::Sent {
            self.convenience.hearth_pending = Some((action, attempt));
        }
        (!running || self.last_dispatch == DispatchOutcome::Sent).then_some(running)
    }

    pub(super) async fn tick_mailbox_travel(
        &mut self,
        snapshot: &Snapshot,
        now: Instant,
    ) -> Option<bool> {
        if !self.mailbox_travel_allowed(snapshot) || snapshot.state.position.moving {
            return None;
        }
        let destination = travel::remembered_service_destination(
            snapshot,
            &self.convenience.remembered_mailboxes,
            now,
            f32::MAX,
        )?;
        if let Some(running) = self.try_service_hearth(snapshot, destination, now).await {
            return Some(running);
        }
        let from = snapshot.state.position.player?;
        let distance = from.point.distance(destination.point);
        if !(5.0..=MAILBOX_RADIUS).contains(&distance) {
            return None;
        }
        let attempt = MailboxAttempt {
            player: snapshot.state.session.character_guid?,
            destination,
            mailbox_generation: snapshot.state.inventory.mailbox.generation,
            new_mail: snapshot.state.session.new_mail,
            free_slots: snapshot
                .state
                .inventory
                .free_slots_authoritative
                .then_some(snapshot.state.inventory.free_slots),
        };
        if self.convenience.mailbox_attempt == Some(attempt) {
            return None;
        }
        self.convenience.mailbox_attempt = Some(attempt);
        let original_work = self.current_work.clone();
        let work = self.set_work(QuestWorkKey::TravelToObjective {
            quest: 0,
            objective: 0,
            destination,
        });
        self.queue_world_movement(
            destination,
            5.0,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::Mailbox,
        );
        self.current_work = original_work;
        Some(true)
    }
}
