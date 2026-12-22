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

#[derive(Default)]
pub(super) struct PveInterrupts {
    attempted: BTreeMap<EntityId, CastKey>,
}

impl LaneEngine {
    /// A prior queue request is not a confirmed cast. Only suppress replay of
    /// the observed opportunity in the decision snapshot; keep server state intact.
    pub(super) fn combat_snapshot(&self) -> Snapshot {
        let mut snapshot = Snapshot::from_state(&self.state.authoritative);
        if let Some((attempted_at, sent)) = self.last_overpower_attempt
            && sent.elapsed() < Duration::from_secs(9)
        {
            let caps = &mut snapshot.state.capabilities;
            if caps
                .overpower_combo
                .is_some_and(|(_, at)| at <= attempted_at)
            {
                caps.overpower_combo = None;
            }
            // A re-sent aura duration is not proof of a new proc. Prefer losing
            // part of an overlapping window over repeating an unconfirmed queue.
            caps.taste_for_blood_consumed = true;
        }
        snapshot
    }

    /// Only react on the melee target the quest already selected. Unlike an
    /// ordinary cast proposal this path may not turn, move, or dismount to cast.
    pub(super) async fn try_pending_overpower(&mut self, target: EntityId) -> Option<bool> {
        let state = &self.state.authoritative;
        if state.capabilities.class_id != Some(1)
            || !self.state.runnable()
            || self.state.activation != ActivationStage::Act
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
        let now_ms = Millis::wall_clock_now().0;
        let snapshot = self.combat_snapshot();
        let spell = wow_policy::combat::selector::select_overpower(&snapshot, target, now_ms)?;
        let action_id = ActionId(self.next_action);
        let command = GameplayCommand::Cast {
            spell,
            target: Some(target),
        };
        let action = ProposedAction {
            id: action_id,
            task: TaskId(self.next_task),
            origin: PlanOrigin::SystemPolicy,
            stamp: self.state.stamp(),
            command: command.clone(),
        };
        let ValidationOutcome::Sendable(action) =
            finalize(&snapshot, self.validation_context(), action)
        else {
            return None;
        };
        self.next_action = self.next_action.wrapping_add(1).max(1);
        self.next_task = self.next_task.wrapping_add(1).max(1);
        if self.diagnostics.is_some() {
            self.combat_evidence.record_selection(
                &snapshot,
                target,
                &Ok(wow_policy::combat::selector::CombatAction {
                    command,
                    cycle: Duration::ZERO, // existing pending combat cycle is unchanged
                }),
                self.warrior_next_swing.blocks_another_queue(),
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
        let state = &self.state.authoritative;
        let cast = state.active_casts.get(&target)?;
        let now_ms = Millis::wall_clock_now().0;
        let cast_key = CastKey::from(cast);
        if cast.ends_at_ms <= now_ms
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
                active.ends_at_ms > now_ms && CastKey::from(active) == *attempted
            })
        });
        if self.pve_interrupts.attempted.contains_key(&target)
            || self.pve_interrupts.attempted.len() >= MAX_OBSERVED_INTERRUPTS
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
        if self.behind_reposition_pending.contains(&(spell, target))
            || self
                .behind_retry_after
                .get(&(spell, target))
                .is_some_and(|until| *until > Instant::now())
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
        self.pve_interrupts.attempted.insert(target, cast_key);
        let running = self.send_validated_action(action).await;
        self.diagnostic(
            DiagnosticStream::Transition,
            "pve_interrupt_attempt",
            serde_json::json!({
                "action_id": action_id,
                "hostile_spell": cast_key.spell,
                "response_spell": spell,
                "queued": running,
            }),
        );
        Some(running)
    }
}
