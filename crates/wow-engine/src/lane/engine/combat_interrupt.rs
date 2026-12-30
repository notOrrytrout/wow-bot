use super::*;
use wow_state::authoritative::ActiveCastState;
use wow_state::entities::EntityKind;

const MAX_OBSERVED_INTERRUPTS: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
struct CastKey {
    spell: u32,
    started_at_ms: u64,
}

impl From<&ActiveCastState> for CastKey {
    fn from(cast: &ActiveCastState) -> Self {
        Self {
            spell: cast.spell,
            started_at_ms: cast.started_at_ms,
        }
    }
}

#[derive(Clone, Copy)]
struct InterruptAttempt {
    cast: CastKey,
    action: ActionId,
    accepted: bool,
    context: EconomicReceiptContext,
}

#[derive(Default)]
pub(super) struct PveInterrupts {
    attempted: BTreeMap<EntityId, InterruptAttempt>,
    deferred: BTreeMap<EntityId, CastKey>,
    overpower_proc_deferred: bool,
}

impl LaneEngine {
    pub(super) fn interrupt_transport_result(&mut self, action: ActionId, accepted: bool) {
        if accepted {
            for attempt in self.pve_interrupts.attempted.values_mut() {
                if attempt.action == action {
                    attempt.accepted = true;
                }
            }
            return;
        }
        let now_ms = Millis::wall_clock_now().0;
        let rejected = self
            .pve_interrupts
            .attempted
            .iter()
            .find_map(|(&target, attempt)| {
                (attempt.action == action
                    && !attempt.accepted
                    && attempt.context.receipt_matches(&self.state)
                    && self
                        .state
                        .authoritative
                        .active_casts
                        .get(&target)
                        .is_some_and(|cast| {
                            cast.ends_at_ms > now_ms && CastKey::from(cast) == attempt.cast
                        }))
                .then_some((target, attempt.cast))
            });
        if let Some((target, cast)) = rejected {
            self.pve_interrupts.attempted.remove(&target);
            self.pve_interrupts.deferred.insert(target, cast);
        }
    }

    /// An actual queue acceptance consumes only this observed opportunity
    /// locally. A fresh dodge or explicit aura absence can re-admit later work.
    pub(super) fn record_overpower_attempt(&mut self, at: u64) {
        self.last_overpower_attempt = Some((at, Instant::now()));
        if let Some(player) = self.authoritative_player_id() {
            self.pve_interrupts.overpower_proc_deferred |= self
                .state
                .authoritative
                .auras
                .self_cast_auras(player, wow_state::capabilities::TASTE_FOR_BLOOD_PROC)
                .next()
                .is_some();
        }
    }

    /// The reducer has already applied this authoritative aura observation.
    /// A duration refresh alone is not proof of a new proc application.
    pub(super) fn observe_overpower_proc(&mut self, observation: &ProtocolObservation) {
        let entity = match observation {
            ProtocolObservation::AuraSnapshot { entity, .. }
            | ProtocolObservation::AuraSlot { entity, .. } => *entity,
            _ => return,
        };
        if self.authoritative_player_id() == Some(entity)
            && self
                .state
                .authoritative
                .auras
                .self_cast_auras(entity, wow_state::capabilities::TASTE_FOR_BLOOD_PROC)
                .next()
                .is_none()
        {
            self.pve_interrupts.overpower_proc_deferred = false;
        }
    }

    /// A prior queue request is not a confirmed cast. Only suppress replay of
    /// the observed opportunity in the decision snapshot; keep server state intact.
    pub(super) fn combat_snapshot(&self) -> Snapshot {
        let mut snapshot = Snapshot::from_state(&self.state.authoritative);
        let caps = &mut snapshot.state.capabilities;
        if let Some((attempted_at, _)) = self.last_overpower_attempt
            && caps
                .overpower_combo
                .is_some_and(|(_, at)| at <= attempted_at)
        {
            caps.overpower_combo = None;
        }
        if self.pve_interrupts.overpower_proc_deferred {
            caps.taste_for_blood_consumed = true;
        }
        snapshot
    }

    /// A pending melee opportunity may not turn, move, or dismount to cast.
    fn pending_warrior_melee_opportunity_safe(&self, target: EntityId) -> bool {
        let state = &self.state.authoritative;
        state.capabilities.class_id == Some(1)
            && self.state.runnable()
            && self.state.activation == ActivationStage::Act
            && self.player_life_status() == PlayerLifeStatus::Alive
            && self.pending_debug.is_none()
            && self.pending_dismount.is_none()
            && self.pending_movement.is_none()
            && self.pending_facing.is_none()
            && !state.position.moving
            && state.control.mover.is_none()
            && state.transport.attached != Some(true)
            && self.player_is_on_foot()
            && !self.los_blocked.contains(&target)
            && !self.server_range_recovery.contains_key(&target)
    }

    pub(super) async fn try_pending_overpower(&mut self, target: EntityId) -> Option<bool> {
        if !self.pending_warrior_melee_opportunity_safe(target) {
            return None;
        }
        let now_ms = Millis::wall_clock_now().0;
        let snapshot = self.combat_snapshot();
        let spell = wow_policy::combat::selector::select_overpower(&snapshot, target, now_ms)?;
        self.send_pending_warrior_melee_opportunity(
            &snapshot,
            target,
            GameplayCommand::Cast {
                spell,
                target: Some(target),
            },
        )
        .await
    }

    /// Do not defer a newly ready next-swing opportunity to a generic combat
    /// cycle. Select it through the same rotation/readiness guard, and leave
    /// the existing combat cycle and authoritative queue lifecycle intact.
    pub(super) async fn try_pending_next_swing(&mut self, target: EntityId) -> Option<bool> {
        if !self.pending_warrior_melee_opportunity_safe(target) || self.world_transfer_held {
            return None;
        }
        let snapshot = self.combat_snapshot();
        if !self.solo_quest_next_swing_scope(&snapshot)
            || self.next_swing_blocked_for(&snapshot, target)
        {
            return None;
        }
        let selected = wow_policy::combat::selector::select_action_with_next_swing_guard(
            &snapshot, target, false,
        )
        .ok()?;
        if !matches!(&selected.command, GameplayCommand::Cast { spell, target: Some(victim) }
            if *victim == target && wow_policy::combat::selector::is_warrior_next_swing(*spell))
        {
            return None;
        }
        self.send_pending_warrior_melee_opportunity(&snapshot, target, selected.command)
            .await
    }

    async fn send_pending_warrior_melee_opportunity(
        &mut self,
        snapshot: &Snapshot,
        target: EntityId,
        command: GameplayCommand,
    ) -> Option<bool> {
        let action = ProposedAction {
            id: ActionId(self.next_action),
            task: TaskId(self.next_task),
            origin: PlanOrigin::SystemPolicy,
            stamp: self.state.stamp(),
            command: command.clone(),
        };
        let ValidationOutcome::Sendable(action) =
            finalize(snapshot, self.validation_context(), action)
        else {
            return None;
        };
        self.next_action = self.next_action.wrapping_add(1).max(1);
        self.next_task = self.next_task.wrapping_add(1).max(1);
        if self.diagnostics.is_some() {
            let blocked = self.next_swing_blocked_for(snapshot, target);
            self.combat_evidence.record_selection(
                snapshot,
                target,
                &Ok(wow_policy::combat::selector::CombatAction {
                    command,
                    cycle: Duration::ZERO, // existing pending combat cycle is unchanged
                }),
                blocked,
            );
        }
        Some(self.send_validated_action(action).await)
    }

    /// A ready response to the currently selected PvE caster must not wait for
    /// another damage cycle, or schedule movement/facing that could outlive it.
    pub(super) async fn try_pve_interrupt(
        &mut self,
        target: EntityId,
        recovery: bool,
    ) -> Option<bool> {
        if self.proxy.capacity() == 0 {
            self.last_dispatch = DispatchOutcome::Rejected;
            return None;
        }
        let state = &self.state.authoritative;
        let cast = state.active_casts.get(&target)?;
        let now_ms = Millis::wall_clock_now().0;
        let cast_key = CastKey::from(cast);
        if cast.ends_at_ms <= now_ms
            || self.own_active_cast(now_ms)
            || !self.state.runnable()
            || self.player_life_status() != PlayerLifeStatus::Alive
            || self.pending_debug.is_some()
            || self.pending_dismount.is_some()
            || self.pending_movement.is_some()
            || self.pending_facing.is_some()
            || state.position.moving
            || state.control.mover.is_some()
            || state.transport.attached == Some(true)
            || !self.player_is_on_foot()
            || self.los_blocked.contains(&target)
            || self.server_range_recovery.contains_key(&target)
        {
            return None;
        }
        let enemy = state.entities.0.get(&target)?;
        let (from, to) = state.position.player.zip(enemy.position)?;
        if enemy.kind != EntityKind::Unit
            || wow_policy::combat::engagement::pve_target_explicitly_disqualified(state, target)
            || !enemy.hostile
            || enemy.is_dead()
            || from.map != to.map
            || !from.point.is_finite()
            || !to.point.is_finite()
        {
            return None;
        }

        self.pve_interrupts.attempted.retain(|id, attempted| {
            state.active_casts.get(id).is_some_and(|active| {
                active.ends_at_ms > now_ms && CastKey::from(active) == attempted.cast
            })
        });
        self.pve_interrupts.deferred.retain(|id, key| {
            state
                .active_casts
                .get(id)
                .is_some_and(|active| active.ends_at_ms > now_ms && CastKey::from(active) == *key)
        });
        if self.pve_interrupts.attempted.contains_key(&target)
            || self.pve_interrupts.deferred.contains_key(&target)
            || self.pve_interrupts.attempted.len() + self.pve_interrupts.deferred.len()
                >= MAX_OBSERVED_INTERRUPTS
        {
            return None;
        }
        let snapshot = Snapshot::from_state(state);
        if !recovery
            && matches!(
                self.state.mission.intent,
                MissionIntent::Party { .. } | MissionIntent::Raid { .. }
            )
            && !wow_policy::group::encounter::observed_group_cast(&snapshot, target, now_ms)
        {
            return None;
        }
        if recovery
            && !wow_policy::combat::engagement::is_attacking_player_or_group(&snapshot, target)
        {
            return None;
        }
        // The projection does not say whether the enemy spell is interruptible.
        // Reuse the existing known-spell readiness policy; report only an attempt.
        let spell = wow_policy::combat::selector::select_interrupt(&snapshot, target, now_ms)?;
        let key = (spell, target);
        if self.behind_reposition_pending.contains(&key)
            || self
                .behind_retry_after
                .get(&key)
                .is_some_and(|entry| self.target_deferral_current(target, entry))
        {
            return None;
        }
        let action_id = ActionId(self.next_action);
        let action = ProposedAction {
            id: action_id,
            task: TaskId(self.next_task),
            origin: if recovery {
                PlanOrigin::Recovery
            } else {
                PlanOrigin::SystemPolicy
            },
            stamp: self.state.stamp(),
            command: GameplayCommand::Cast {
                spell,
                target: Some(target),
            },
        };
        let ValidationOutcome::Sendable(action) =
            finalize(&snapshot, self.validation_context(), action)
        else {
            return None;
        };

        self.next_action = self.next_action.wrapping_add(1).max(1);
        self.next_task = self.next_task.wrapping_add(1).max(1);
        let context = EconomicReceiptContext::capture(&self.state);
        let urgent_cast =
            recovery || wow_policy::combat::engagement::attackers(&snapshot).contains(&target);
        self.last_dispatch = DispatchOutcome::Rejected;
        let running = self
            .send_validated_action_with_stop_policy(action, urgent_cast)
            .await;
        let sent = self.last_dispatch == DispatchOutcome::Sent;
        if sent {
            self.pve_interrupts.attempted.insert(
                target,
                InterruptAttempt {
                    cast: cast_key,
                    action: action_id,
                    accepted: false,
                    context,
                },
            );
        }
        // No admitted action means no physical request. Subsequent current
        // capacity/validation evidence may make this exact cast eligible,
        // without a retry clock or a claim that the server rejected it.
        self.diagnostic(
            DiagnosticStream::Transition,
            "pve_interrupt_attempt",
            serde_json::json!({
                "action_id": action_id,
                "hostile_spell": cast_key.spell,
                "response_spell": spell,
                "queued": sent,
            }),
        );
        (sent || !running).then_some(running)
    }
}
