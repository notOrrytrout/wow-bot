//! A bounded preference for opening disease applications on an existing
//! PvE target. Attempted does not mean applied; only aura observations can
//! establish that. Silence or leaving visibility never rearms an opener.
use super::*;
use wow_policy::combat::{pestilence::RefreshWindow, selector::DeathKnightDisease};

const MAX_TRACKED_TARGETS: usize = 4_096;

#[derive(Default)]
struct DiseaseAttempts {
    openers: u8,
    glyph_refresh: Option<RefreshWindow>,
}

#[derive(Default)]
pub(super) struct DeathKnightOpeners {
    attempted_by_target: BTreeMap<EntityId, DiseaseAttempts>,
}

impl DeathKnightOpeners {
    pub(super) fn permits(&self, target: EntityId, disease: DeathKnightDisease) -> bool {
        match self.attempted_by_target.get(&target) {
            Some(attempts) => attempts.openers & bit(disease) == 0,
            None => self.attempted_by_target.len() < MAX_TRACKED_TARGETS,
        }
    }

    pub(super) fn record_queued(&mut self, target: EntityId, disease: DeathKnightDisease) {
        if self.permits(target, disease) {
            self.attempted_by_target.entry(target).or_default().openers |= bit(disease);
        }
    }

    fn can_record_all(
        &self,
        refresh_source: Option<EntityId>,
        attempts: &[(EntityId, DeathKnightDisease)],
    ) -> bool {
        let new_targets = attempts
            .iter()
            .map(|(target, _)| *target)
            .chain(refresh_source)
            .filter(|target| !self.attempted_by_target.contains_key(target))
            .collect::<BTreeSet<_>>();
        self.attempted_by_target.len() + new_targets.len() <= MAX_TRACKED_TARGETS
    }

    pub(super) fn observe(&mut self, observation: &ProtocolObservation) {
        match observation {
            ProtocolObservation::EnteredWorld { .. }
            | ProtocolObservation::WorldChanged { .. }
            | ProtocolObservation::LeftWorld => self.attempted_by_target.clear(),
            ProtocolObservation::CreatureKilled { victim, .. } => {
                self.attempted_by_target.remove(victim);
            }
            ProtocolObservation::EntityUpsert { entity } if entity.is_dead() => {
                self.attempted_by_target.remove(&entity.id);
            }
            _ => {}
        }
    }
}

impl LaneEngine {
    pub(super) async fn try_pestilence(
        &mut self,
        snapshot: &Snapshot,
        source: EntityId,
        recovery: bool,
    ) -> Option<bool> {
        use wow_policy::combat::pestilence::{PESTILENCE, plan_pestilence};

        if snapshot.state.capabilities.class_id != Some(6) {
            return None;
        }
        let plan = plan_pestilence(
            snapshot,
            source,
            Millis::wall_clock_now(),
            self.death_knight_openers
                .attempted_by_target
                .get(&source)
                .and_then(|attempts| attempts.glyph_refresh),
            |target, disease| self.death_knight_openers.permits(target, disease),
        )?;
        if !self.death_knight_openers.can_record_all(
            plan.primary_refresh.map(|_| source),
            &plan.possible_applications,
        ) {
            return None;
        }
        let command = GameplayCommand::Cast {
            spell: PESTILENCE,
            target: Some(source),
        };
        let action = ProposedAction {
            id: ActionId(self.next_action),
            task: TaskId(self.next_task),
            origin: if recovery {
                PlanOrigin::Recovery
            } else {
                PlanOrigin::SystemPolicy
            },
            stamp: self.state.stamp(),
            command: command.clone(),
        };
        let ValidationOutcome::Sendable(action) =
            finalize(snapshot, self.validation_context(), action)
        else {
            // Do not queue approach or facing for a transient area snapshot.
            return None;
        };
        self.next_action = self.next_action.wrapping_add(1).max(1);
        self.next_task = self.next_task.wrapping_add(1).max(1);
        let running = self.send_validated_action(action).await;
        if self.last_dispatch == DispatchOutcome::Sent {
            let cycle = Duration::from_secs(3);
            if !recovery {
                self.pending_quest_action = Some(self.combat_pending(source, cycle));
            }
            if let Some(window) = plan.primary_refresh {
                self.death_knight_openers
                    .attempted_by_target
                    .entry(source)
                    .or_default()
                    .glyph_refresh = Some(window);
            }
            let exposure_count = plan.possible_applications.len();
            for (recipient, disease) in plan.possible_applications {
                self.death_knight_openers.record_queued(recipient, disease);
            }
            if self.diagnostics.is_some() {
                self.combat_evidence.record_selection(
                    snapshot,
                    source,
                    &Ok(wow_policy::combat::selector::CombatAction { command, cycle }),
                    false,
                );
            }
            self.diagnostic(
                DiagnosticStream::Transition,
                "death_knight_pestilence_queued",
                serde_json::json!({"spell":PESTILENCE, "source":source, "possible_disease_applications":exposure_count, "primary_glyph_refresh_intended":plan.primary_refresh.is_some()}),
            );
        }
        Some(running)
    }
}

fn bit(disease: DeathKnightDisease) -> u8 {
    match disease {
        DeathKnightDisease::FrostFever => 1,
        DeathKnightDisease::BloodPlague => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use DeathKnightDisease::{BloodPlague, FrostFever};
    use wow_state::{
        AuthoritativeState,
        capabilities::RuneState,
        entities::{EntityKind, EntityState},
    };

    #[test]
    fn death_knight_openers_rearm_on_death_not_visibility_loss() {
        let target = EntityId(9);
        let other = EntityId(10);
        let mut book = DeathKnightOpeners::default();
        book.record_queued(target, FrostFever);
        book.observe(&ProtocolObservation::EntityRemoved { entity: target });
        assert!(!book.permits(target, FrostFever));
        assert!(book.permits(target, BloodPlague));
        assert!(book.permits(other, FrostFever));
        book.record_queued(other, FrostFever);
        book.observe(&ProtocolObservation::CreatureKilled {
            killer: EntityId(1),
            victim: target,
        });
        assert!(book.permits(target, FrostFever));
        assert!(!book.permits(other, FrostFever));
        book.observe(&ProtocolObservation::LeftWorld);
        assert!(book.permits(other, FrostFever));
    }

    #[test]
    fn death_knight_opener_memory_saturates_without_replaying_an_old_target() {
        let mut book = DeathKnightOpeners::default();
        for id in 1..=MAX_TRACKED_TARGETS as u64 {
            book.record_queued(EntityId(id), FrostFever);
        }
        let next = EntityId(MAX_TRACKED_TARGETS as u64 + 1);
        book.record_queued(next, FrostFever);
        assert!(!book.permits(next, FrostFever));
        assert!(!book.permits(EntityId(1), FrostFever));
        assert!(book.permits(EntityId(1), BloodPlague));
        assert_eq!(book.attempted_by_target.len(), MAX_TRACKED_TARGETS);
    }

    fn death_knight_quest_fixture() -> (AuthoritativeState, EntityId, EntityId) {
        let player = EntityId(1);
        let enemy = EntityId(2);
        let at = WorldPosition::default();
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.position.player = Some(at);
        state.capabilities.class_id = Some(6);
        // Blood's ordinary priorities prefer Death Strike; this fixture
        // proves the engine selects the applications before that rotation.
        state.capabilities.specialization_tree = Some(0);
        state.capabilities.spells.extend([45477, 45462, 45463]);
        state.capabilities.runes = Some(
            [0, 0, 1, 1, 2, 2]
                .into_iter()
                .map(|rune_type| RuneState {
                    rune_type,
                    ready: true,
                })
                .collect(),
        );
        state.inventory.equipment_slots_authoritative = true;
        state.inventory.equipped_items.insert(15, 12282);
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                health: Some((100, 100)),
                power_type: Some(6),
                power: Some((100, 1000)),
                unit_flags: Some(0x0008_0000),
                mount_display_id: Some(0),
                shapeshift_form: Some(0),
                aura_state: Some(0),
                position: Some(at),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            enemy,
            EntityState {
                id: enemy,
                kind: EntityKind::Unit,
                health: Some((90, 100)),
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
        (state, player, enemy)
    }

    #[tokio::test]
    async fn death_knight_real_quest_tick_opens_once_with_each_disease_then_continues() {
        let (state, _, enemy) = death_knight_quest_fixture();
        let (mut engine, mut proxy) =
            super::super::tests::test_engine(Mission::quest(MissionId(1)), state);
        engine.state.pause.insert(PauseReasons::PLAYER_CONTROL);
        assert!(engine.tick_mission().await);
        assert!(proxy.try_recv().is_err());
        engine.state.pause.remove(PauseReasons::PLAYER_CONTROL);

        for spell in [45477, 45462, 45463] {
            // Advance the pacing gate; deliberately send no aura, success,
            // or rejection for either opener. Silence must not hold combat.
            engine
                .combat_evidence
                .expire_recovery_cast_response_for_test();
            engine.last_survival_attack = None;
            assert!(engine.tick_mission().await);
            let WorkerToProxy::Action(action) = proxy.try_recv().expect("normal combat action")
            else {
                panic!("expected a typed cast");
            };
            assert_eq!(
                action.command(),
                &GameplayCommand::Cast {
                    spell,
                    target: Some(enemy)
                }
            );
            assert!(engine.pending_movement.is_none());
        }
    }

    #[tokio::test]
    async fn glyphed_pestilence_refreshes_primary_once_without_renewed_evidence() {
        use wow_policy::combat::pestilence::PESTILENCE;
        let (mut state, player, source) = death_knight_quest_fixture();
        state.capabilities.spells.insert(PESTILENCE);
        state.capabilities.active_glyph_properties = Some(vec![772]);
        let now = Millis::wall_clock_now().0;
        let auras: Vec<_> = [55095, 55078]
            .into_iter()
            .enumerate()
            .map(|(slot, spell)| wow_state::auras::AuraInstance {
                slot: slot as u8,
                spell,
                positive: Some(false),
                caster: Some(player),
                max_duration_ms: Some(15_000),
                remaining_ms: Some(3_000),
                observed_at_ms: Some(now),
            })
            .collect();
        wow_state::reduce(
            &mut state,
            ProtocolObservation::AuraSnapshot {
                entity: source,
                auras: auras.clone(),
            },
        );
        let (mut engine, mut proxy) =
            super::super::tests::test_engine(Mission::quest(MissionId(1)), state);
        assert!(engine.tick_mission().await);
        let WorkerToProxy::Action(action) = proxy.try_recv().expect("glyphed primary refresh")
        else {
            panic!("expected typed Pestilence cast");
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::Cast {
                spell: PESTILENCE,
                target: Some(source)
            }
        );
        let observed: Vec<_> = engine.state.authoritative.auras.by_entity[&source]
            .values()
            .cloned()
            .collect();
        assert_eq!(observed, auras, "sending never fabricates refreshed timers");
        engine
            .combat_evidence
            .expire_recovery_cast_response_for_test();
        engine.last_survival_attack = None;
        assert!(engine.tick_mission().await);
        let WorkerToProxy::Action(next) = proxy.try_recv().expect("ordinary response") else {
            panic!("expected combat to continue");
        };
        assert!(!matches!(
            next.command(),
            GameplayCommand::Cast {
                spell: PESTILENCE,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn pestilence_quest_tick_spreads_once_then_returns_to_combat_without_aura_reply() {
        use wow_policy::combat::pestilence::PESTILENCE;
        let (mut state, player, source) = death_knight_quest_fixture();
        let add = EntityId(3);
        state.capabilities.spells.insert(PESTILENCE);
        let mut secondary = state.entities.0[&source].clone();
        secondary.id = add;
        secondary.combat_reach_yards = Some(1.5);
        secondary.position.as_mut().unwrap().point.x = 6.;
        state.entities.0.insert(add, secondary);
        wow_state::reduce(
            &mut state,
            ProtocolObservation::AuraSnapshot {
                entity: source,
                auras: vec![wow_state::auras::AuraInstance {
                    slot: 0,
                    spell: 55095,
                    positive: Some(false),
                    caster: Some(player),
                    max_duration_ms: Some(15_000),
                    remaining_ms: Some(15_000),
                    observed_at_ms: Some(Millis::wall_clock_now().0),
                }],
            },
        );
        let (mut engine, mut proxy) =
            super::super::tests::test_engine(Mission::quest(MissionId(1)), state);
        engine.state.pause.insert(PauseReasons::PLAYER_CONTROL);
        assert!(engine.tick_mission().await);
        assert!(proxy.try_recv().is_err());
        engine.state.pause.remove(PauseReasons::PLAYER_CONTROL);
        assert!(engine.tick_mission().await);
        let WorkerToProxy::Action(action) = proxy.try_recv().expect("ready spread") else {
            panic!("expected a spell cast");
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::Cast {
                spell: PESTILENCE,
                target: Some(source)
            }
        );
        assert!(engine.pending_movement.is_none());
        assert!(!engine.death_knight_openers.permits(add, FrostFever));
        assert!(engine.death_knight_openers.permits(add, BloodPlague));
        assert!(
            !engine
                .state
                .authoritative
                .auras
                .by_entity
                .contains_key(&add)
        );
        engine
            .combat_evidence
            .expire_recovery_cast_response_for_test();
        engine.last_survival_attack = None;
        assert!(engine.tick_mission().await);
        let WorkerToProxy::Action(next) = proxy.try_recv().expect("ordinary response") else {
            panic!("expected combat to continue");
        };
        assert!(!matches!(
            next.command(),
            GameplayCommand::Cast {
                spell: PESTILENCE,
                ..
            }
        ));
    }
}
