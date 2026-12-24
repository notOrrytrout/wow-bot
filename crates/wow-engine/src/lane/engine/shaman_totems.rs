//! Queue a support totem only on the normal PvE path, after urgent choices.
use super::*;
use wow_policy::combat::shaman::select_support_totem;

#[derive(Default)]
pub(super) struct TotemDispatch {
    attempted_revision: [Option<u64>; 4],
    next_placement_at: Option<Instant>,
    last_mana: Option<u32>,
}

impl LaneEngine {
    pub(super) async fn try_shaman_support_totem(
        &mut self,
        snapshot: &Snapshot,
        enemy: EntityId,
        normal_command: &GameplayCommand,
        recovery: bool,
    ) -> Option<bool> {
        // Only defer ordinary damage. Healing, control, and recovery keep
        // their existing priority, and the bot never moves to place a totem.
        // Direct PvE attackers arrive through Recovery even in healthy quest combat.
        if snapshot.state.capabilities.class_id != Some(7)
            || !matches!(
                self.state.mission.intent,
                MissionIntent::Quest | MissionIntent::Goal { .. }
            )
            || !self.state.runnable()
            || self.state.activation != ActivationStage::Act
            || self.player_life_status() != PlayerLifeStatus::Alive
            || self.pending_movement.is_some()
            || self.pending_facing.is_some()
            || self.pending_dismount.is_some()
            || self.pending_debug.is_some()
            || !self.player_is_on_foot()
            || !ordinary_damage_targets(normal_command, enemy)
        {
            return None;
        }
        let now = Instant::now();
        if self
            .shaman_totems
            .next_placement_at
            .is_some_and(|at| at > now)
        {
            return None;
        }
        let owner = EntityId(snapshot.state.session.character_guid?);
        let mana = snapshot.state.entities.0.get(&owner)?.power?.0;
        if self.shaman_totems.last_mana == Some(mana) {
            // Don't budget another support cast against pre-spend mana.
            return None;
        }
        let plan = select_support_totem(snapshot, enemy, Millis::wall_clock_now(), |slot, rev| {
            self.shaman_totems.attempted_revision[slot as usize] != Some(rev)
        })?;
        let command = GameplayCommand::Cast {
            spell: plan.spell,
            target: None,
        };
        let cycle = Duration::from_secs(1);
        let running = if recovery {
            self.dispatch_survival_action(command.clone(), Some(enemy))
                .await
        } else {
            self.dispatch_quest_semantic(command.clone(), self.combat_pending(enemy, cycle))
                .await
        };
        if self.last_dispatch == DispatchOutcome::Sent {
            // It may have landed even if the reply was absent. Never retry
            // this slot against the same evidence; restore it on a server
            // replacement, exact removal, or a new world scope.
            self.shaman_totems.attempted_revision[plan.slot as usize] = Some(plan.vacant_revision);
            self.shaman_totems.next_placement_at = Some(now + Duration::from_secs(6));
            self.shaman_totems.last_mana = Some(mana);
            if self.diagnostics.is_some() {
                self.combat_evidence.record_selection(
                    snapshot,
                    enemy,
                    &Ok(wow_policy::combat::selector::CombatAction { command, cycle }),
                    false,
                );
            }
            self.diagnostic(
                DiagnosticStream::Transition,
                "shaman_totem_queued",
                serde_json::json!({"spell":plan.spell,"slot":plan.slot,"vacant_revision":plan.vacant_revision}),
            );
            return Some(running);
        }
        if !running {
            return Some(false);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_state::{
        AuthoritativeState,
        entities::{EntityKind, EntityState},
        totems::{OwnedTotem, TotemSlot},
    };

    #[tokio::test]
    async fn shaman_support_uses_the_real_pve_dispatch_and_does_not_replay_silence() {
        let mut state = AuthoritativeState::default();
        let player = EntityId(1);
        let enemy = EntityId(2);
        let at = WorldPosition::default();
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.position.player = Some(at);
        state.capabilities.class_id = Some(7);
        state.capabilities.specialization_tree = Some(1);
        state.capabilities.spells.extend([403, 8075]);
        state.inventory.totals_authoritative = true;
        state.inventory.items.insert(5175, 1);
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                health: Some((100, 100)),
                base_mana: Some(100),
                power_type: Some(0),
                power: Some((100, 100)),
                power_cost_modifiers: Some([0; 7]),
                power_cost_multipliers: Some([0.0; 7]),
                shapeshift_form: Some(0),
                aura_state: Some(0),
                mount_display_id: Some(0),
                unit_flags: Some(0x0008_0000),
                position: Some(at),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            enemy,
            EntityState {
                id: enemy,
                kind: EntityKind::Unit,
                health: Some((100, 100)),
                hostile: true,
                target: Some(player),
                unit_flags: Some(0x0008_0000),
                position: Some(WorldPosition {
                    point: Vec3::new(3., 0., 0.),
                    ..at
                }),
                ..Default::default()
            },
        );
        // The fixture's on-foot state includes complete negative aura evidence.
        reduce(
            &mut state,
            ProtocolObservation::AuraSnapshot {
                entity: player,
                auras: vec![],
            },
        );
        reduce(
            &mut state,
            ProtocolObservation::OwnedTotemCreated {
                owner: player,
                totem: OwnedTotem {
                    slot: TotemSlot::Earth,
                    guid: EntityId(9),
                    spell: 8071,
                    observed_at: Millis(1),
                    expires_at: Millis(2),
                },
            },
        );
        let (mut engine, mut proxy) =
            super::super::tests::test_engine(Mission::quest(MissionId(1)), state);
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        engine.state.pause.insert(PauseReasons::PLAYER_CONTROL);
        assert_eq!(
            engine
                .try_shaman_support_totem(&snapshot, enemy, &GameplayCommand::Attack(enemy), true)
                .await,
            None
        );
        assert!(proxy.try_recv().is_err());
        engine.state.pause.remove(PauseReasons::PLAYER_CONTROL);

        // Normal mission tick routes a fighting quest Shaman through PvE
        // recovery; this must not accidentally make totems unreachable.
        assert!(engine.tick_mission().await);
        let WorkerToProxy::Action(first) =
            proxy.try_recv().expect("support totem from normal combat")
        else {
            panic!("expected a combat action")
        };
        assert_eq!(first.origin(), PlanOrigin::Recovery);
        assert_eq!(
            first.command(),
            &GameplayCommand::Cast {
                spell: 8075,
                target: None
            }
        );
        assert!(engine.pending_movement.is_none());

        // Even after the pacing interval, the old vacancy does not authorize
        // another cast; normal damage keeps running instead.
        engine.shaman_totems.next_placement_at = Some(Instant::now());
        engine
            .combat_evidence
            .expire_recovery_cast_response_for_test();
        engine.last_survival_attack = None;
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&player)
            .unwrap()
            .power = Some((90, 100));
        assert!(engine.tick_mission().await);
        if let Ok(WorkerToProxy::Action(next)) = proxy.try_recv() {
            assert_ne!(
                next.command(),
                &GameplayCommand::Cast {
                    spell: 8075,
                    target: None
                }
            );
        }
    }
}
