use super::*;

impl LaneEngine {
    /// Once survival yields, restore a confirmed absent demon without waiting
    /// for the ordinary two-second maintenance/quest throttle. Never preempt
    /// an existing owned action, loot transaction, or needed food/drink.
    pub(super) async fn tick_safe_warlock_companion_recovery(
        &mut self,
        snapshot: &Snapshot,
    ) -> Option<bool> {
        if !self
            .state
            .mission
            .permissions
            .contains(PermissionSet::MAINTENANCE)
            || self.pending_movement.is_some()
            || self.pending_facing.is_some()
            || self.pending_dismount.is_some()
            || self.pending_quest_action.is_some()
            || self.pending_accept.is_some()
            || self.pending_turn_in.is_some()
            || self.pending_giver_interaction.is_some()
            || self.active_player_recovery.is_some()
            || snapshot.state.inventory.current_loot.is_some()
            || wow_policy::maintenance::select_player_recovery_item(snapshot).is_some()
        {
            return None;
        }
        let now = Instant::now();
        if snapshot.state.group.lifecycle == wow_state::group::GroupLifecycle::Solo
            && !self.maintenance_transactions_idle(now)
        {
            return None;
        }
        let (spell, player) = wow_policy::maintenance::select_confirmed_warlock_summon(
            snapshot,
            &self.maintenance_retry_after,
            now,
        )?;
        self.dispatch_ready_companion_summon(snapshot, spell, player, now)
            .await
    }

    pub(super) async fn dispatch_ready_companion_summon(
        &mut self,
        snapshot: &Snapshot,
        spell: u32,
        player: EntityId,
        now: Instant,
    ) -> Option<bool> {
        if !wow_policy::maintenance::warlock_companion_recovery_is_safe(snapshot, player) {
            return None;
        }
        self.last_dispatch = DispatchOutcome::Rejected;
        let running = self
            .propose_command(GameplayCommand::SummonPet { spell, player }, false)
            .await;
        if running && self.last_dispatch == DispatchOutcome::Rejected {
            // A definite non-send cannot establish a pet confirmation lease.
            // Delay only this existing family and let valid voluntary work run.
            self.maintenance_retry_after
                .insert((spell, player), now + Duration::from_secs(15));
            return None;
        }
        if self.last_dispatch == DispatchOutcome::Sent {
            self.maintenance_retry_after
                .insert((spell, player), now + Duration::from_secs(15));
            let status = format!("summon_pet:{spell}:{}", player.0);
            if self.last_maintenance_status.as_deref() != Some(&status) {
                tracing::info!(lane=?self.state.lane, spell, ?player, "safe Warlock companion recovery submitted a summon; waiting for observed pet control");
                self.last_maintenance_status = Some(status);
            }
        }
        Some(running)
    }
}
