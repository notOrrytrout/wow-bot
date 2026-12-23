//! Optional, bounded service conveniences. Remembered locations are hints only;
//! live object/item authority is checked again before every interaction.
use super::*;
use wow_policy::travel;

const MEMORY_AGE: Duration = Duration::from_secs(30 * 60);
const MAILBOX_RADIUS: f32 = 250.0;
const RETRY: Duration = Duration::from_secs(5 * 60);
const HEARTH_WAIT: Duration = Duration::from_secs(15);

#[derive(Default)]
pub(super) struct ConvenienceState {
    pub(super) remembered_mailboxes: BTreeMap<u32, (WorldPosition, Instant)>,
    mailbox_retry_after: Option<Instant>,
    bind_retry_after: Option<Instant>,
    hearth_retry_after: Option<Instant>,
    hearth_pending: Option<(WorldPosition, Instant)>,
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
        now: Instant,
    ) -> Option<bool> {
        if !self.runtime_tuning.maintenance.auto_bind_inn_enabled
            || !self.optional_service_safe(snapshot)
            || self
                .convenience
                .bind_retry_after
                .is_some_and(|deadline| deadline > now)
        {
            return None;
        }
        let innkeeper = travel::nearby_bind_inn(snapshot, Millis::wall_clock_now().0)?;
        self.convenience.bind_retry_after = Some(now + Duration::from_secs(10 * 60));
        Some(
            self.propose_command(GameplayCommand::BindInn { innkeeper }, false)
                .await,
        )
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

    /// A normal Hearthstone cast is allowed to settle; survival owns the lane
    /// before this check, and no unconfirmed cast can stall indefinitely.
    pub(super) fn waiting_for_hearth(&mut self, snapshot: &Snapshot, now: Instant) -> bool {
        let Some((home, deadline)) = self.convenience.hearth_pending else {
            return false;
        };
        if now >= deadline
            || !self.runtime_tuning.maintenance.auto_hearthstone_enabled
            || !self
                .state
                .mission
                .permissions
                .contains(PermissionSet::MAINTENANCE | PermissionSet::MOVE)
            || !snapshot.state.session.in_world
            || snapshot.state.session.homebind != Some(home)
            || snapshot.state.control.mover.is_some()
            || snapshot.state.transport.attached == Some(true)
            || snapshot
                .state
                .position
                .player
                .is_some_and(|p| p.map == home.map && p.point.distance(home.point) <= 15.0)
            || wow_policy::combat::engagement::survival_attacker(snapshot).is_some()
        {
            self.convenience.hearth_pending = None;
            return false;
        }
        true
    }

    pub(super) async fn try_service_hearth(
        &mut self,
        snapshot: &Snapshot,
        destination: WorldPosition,
        now: Instant,
    ) -> Option<bool> {
        if !self.runtime_tuning.maintenance.auto_hearthstone_enabled
            || !self.optional_service_safe(snapshot)
            || self
                .convenience
                .hearth_retry_after
                .is_some_and(|deadline| deadline > now)
        {
            return None;
        }
        let command =
            travel::hearthstone_for_service(snapshot, destination, Millis::wall_clock_now().0)?;
        let home = snapshot.state.session.homebind?;
        let running = self.propose_command(command, false).await;
        self.convenience.hearth_retry_after = Some(now + Duration::from_secs(30 * 60));
        if self.last_dispatch == DispatchOutcome::Sent {
            self.convenience.hearth_pending = Some((home, now + HEARTH_WAIT));
        }
        Some(running)
    }

    pub(super) async fn tick_mailbox_travel(
        &mut self,
        snapshot: &Snapshot,
        now: Instant,
    ) -> Option<bool> {
        if !self.mailbox_travel_allowed(snapshot)
            || snapshot.state.position.moving
            || self
                .convenience
                .mailbox_retry_after
                .is_some_and(|deadline| deadline > now)
        {
            return None;
        }
        let destination = travel::remembered_service_destination(
            snapshot,
            &self.convenience.remembered_mailboxes,
            now,
            MEMORY_AGE,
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
        self.convenience.mailbox_retry_after = Some(now + RETRY);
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
