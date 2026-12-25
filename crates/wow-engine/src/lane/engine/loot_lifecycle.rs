//! Local confirmation and recovery for bot-owned loot. A timeout is not a
//! server close, and cannot confirm a collection or close a player's window.
use super::*;
use wow_state::LootOwnership;

pub(super) type QueuedCorpse = (EntityId, Instant, Option<wow_state::entities::EntityState>);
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

#[derive(Default)]
pub(super) struct LootLifecycle {
    open: Option<(EntityId, u64, Instant)>,
    completed: Option<(EntityId, u64)>,
    uncertain: Option<EntityId>,
    movement_handoff: Option<CorpseMovementHandoff>,
}

impl LootLifecycle {
    pub(super) fn observe(
        &mut self,
        inventory: &wow_state::inventory::InventoryState,
        observation: &ProtocolObservation,
        now: Instant,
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
                    self.completed = Some((target, generation));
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

    pub(super) fn completed(&self, target: EntityId, baseline: u64) -> bool {
        self.completed
            .is_some_and(|(id, generation)| id == target && generation > baseline)
    }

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

impl LaneEngine {
    pub(super) fn queue_post_combat_corpse(
        &mut self,
        target: EntityId,
        corpse: Option<wow_state::entities::EntityState>,
    ) {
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
            return;
        }
        if let Some((_, _, cached)) = self
            .post_combat_loot
            .iter_mut()
            .find(|(id, _, _)| *id == target)
        {
            if corpse.is_some() {
                *cached = corpse;
            }
            return;
        }
        if self.post_combat_loot.len() < CORPSE_QUEUE_CAPACITY {
            self.post_combat_loot
                .push_back((target, Instant::now(), corpse));
        }
    }

    pub(super) fn remove_queued_corpse(&mut self, target: EntityId) {
        self.post_combat_loot.retain(|(id, _, _)| *id != target);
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
            || self.loot_lifecycle.completed != Some((target, inventory.bot_loot_generation))
            || !self.post_combat_loot.iter().any(|(id, _, _)| *id == target)
            || matches!(self.pending_quest_action, Some(PendingQuestAction::CorpseLoot { target: pending, .. } | PendingQuestAction::Loot { target: pending, .. }) if pending == target)
        {
            return;
        }
        self.watch_progress(ProgressActivity::Loot, target, ProgressOutcome::Confirmed);
        self.looted_corpses.insert(target);
        self.remove_queued_corpse(target);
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
                    .any(|(id, _, _)| *id == handoff.target)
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
        if self.player_is_dead()
            || state.control.mover.is_some()
            || state.transport.attached == Some(true)
            || state.inventory.trade.open
            || self.fishing.waiting_for_bobber()
            || state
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
                        || state
                            .active_casts
                            .get(&player)
                            .is_some_and(|cast| cast.ends_at_ms > Millis::wall_clock_now().0)
                })
            || !wow_policy::combat::engagement::attackers(&snapshot).is_empty()
        {
            return None;
        }
        if self.pending_movement.is_some()
            && (self
                .ordinary_quest_search_route(&snapshot, false)
                .is_none_or(|route| route.short_recovery.is_some())
                || snapshot.state.group.lifecycle != wow_state::group::GroupLifecycle::Solo
                || !matches!(
                    self.state.mission.intent,
                    MissionIntent::Quest | MissionIntent::Goal { .. }
                )
                || snapshot.state.desync.suspect
                || !self.state.runnable()
                || self.state.activation != ActivationStage::Act)
        {
            return None;
        }
        if self.observed_group_mission()
            && wow_policy::group::encounter::from_observed(&snapshot)
                .preferred_target
                .is_some()
        {
            return None;
        }
        // Local movement ownership was released, but a queued stop is not
        // the server's stop acknowledgement. Do not start another approach
        // until the operational pose is stationary, or defer the corpse on
        // a bounded timeout. Predicted stationarity is not treated as server
        // evidence; normal range/loot confirmation still applies afterward.
        if let Some(handoff) = self.loot_lifecycle.movement_handoff {
            let now = Instant::now();
            if handoff.handoff.operationally_stationary(&state.position) {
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
        if self.pending_quest_action.is_some()
            || self.pending_accept.is_some()
            || self.pending_turn_in.is_some()
            || self.pending_giver_interaction.is_some()
            || self
                .loot_lifecycle
                .blocks_open(&self.state.authoritative.inventory)
        {
            return None;
        }
        // Keep each corpse independent: a rejection, respawn, or stale target
        // must not discard a different kill. Bound the queue and stale waits.
        let now = Instant::now();
        let state = &self.state.authoritative;
        let player_map = self.active_mover_position().map(|position| position.map);
        let stale: Vec<_> = self
            .post_combat_loot
            .iter()
            .filter_map(|(target, queued_at, cached)| {
                let observed = state.entities.0.get(target);
                let dead = observed.is_some_and(|entity| entity.is_dead());
                let stale = now.saturating_duration_since(*queued_at) >= CORPSE_QUEUE_LIFETIME
                    || self.looted_corpses.contains(target)
                    || (!self.bag_full_loot_targets.contains(target)
                        && self
                            .loot_retry_after
                            .get(target)
                            .is_some_and(|(_, retry)| retry.is_none()))
                    || observed.is_some_and(|entity| {
                        entity.health.is_some_and(|(hp, _)| hp > 0)
                            || matches!(
                                entity.kind,
                                wow_state::entities::EntityKind::Player
                                    | wow_state::entities::EntityKind::GameObject
                            )
                    })
                    || observed
                        .or(cached.as_ref())
                        .and_then(|entity| entity.position)
                        .zip(player_map)
                        .is_some_and(|(position, map)| position.map != map)
                    || (!dead
                        && queued_at.elapsed() >= Duration::from_secs(2)
                        && !cached.as_ref().is_some_and(|entity| entity.is_dead()));
                stale.then_some(*target)
            })
            .collect();
        for target in stale {
            self.remove_queued_corpse(target);
        }
        let state = &self.state.authoritative;
        if (state.inventory.free_slots_authoritative && state.inventory.free_slots == 0)
            || !self.bag_full_loot_targets.is_empty()
        {
            return None;
        }
        // Prefer an arrival already in progress, then the first ready kill. A
        // delayed retry must not keep another eligible corpse from being looted.
        let ready = |(target, queued_at, cached): &QueuedCorpse| {
            !self.arrival_target_deferred(*target, now)
                && !self
                    .loot_retry_after
                    .get(target)
                    .is_some_and(|(_, retry)| retry.is_some_and(|deadline| deadline > now))
                && (state
                    .entities
                    .0
                    .get(target)
                    .is_some_and(|entity| entity.is_dead())
                    || queued_at.elapsed() >= Duration::from_secs(2)
                        && cached.as_ref().is_some_and(|entity| entity.is_dead()))
        };
        let selected = self
            .post_combat_loot
            .iter()
            .find(|queued| self.corpses_ready_to_loot.contains(&queued.0) && ready(queued))
            .or_else(|| self.post_combat_loot.iter().find(|queued| ready(queued)));
        let Some(&(target, _, _)) = selected else {
            let (target, _, _) = self.post_combat_loot.front()?;
            self.waiting(format!(
                "post-combat corpse {target} is waiting for death evidence or an interaction/loot retry delay"
            ));
            // A delayed corpse is still eligible for its later retry, but no
            // actionable loot work currently needs to own the scheduler.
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
                1 => Some(Duration::from_secs(5)),
                2 => Some(Duration::from_secs(20)),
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

    pub(super) fn expire_bot_loot(&mut self, now: Instant) {
        let Some(target) = self
            .loot_lifecycle
            .expire(&mut self.state.authoritative.inventory, now)
        else {
            return;
        };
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
