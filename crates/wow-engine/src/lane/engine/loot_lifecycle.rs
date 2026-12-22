//! Local confirmation and recovery for bot-owned loot. A timeout is not a
//! server close, and cannot confirm a collection or close a player's window.
use super::*;
use wow_state::LootOwnership;

const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
// Stock UNIT_FLAG_LOOTING represents the visible corpse-loot pose. It is
// not a window identity, inventory receipt, or close acknowledgement.
const CORPSE_LOOTING_POSE: u32 = 0x0000_0400;

#[derive(Default)]
pub(super) struct LootLifecycle {
    open: Option<(EntityId, u64, Instant)>,
    completed: Option<(EntityId, u64)>,
    uncertain: Option<EntityId>,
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
        if self
            .post_combat_loot
            .as_ref()
            .is_some_and(|(id, _, _)| *id == target)
        {
            self.post_combat_loot = None;
        }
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
