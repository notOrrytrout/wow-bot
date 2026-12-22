//! A bounded preference for opening disease applications on an existing
//! PvE target. Attempted does not mean applied; only aura observations can
//! establish that. Silence or leaving visibility never rearms an opener.
use super::*;
use wow_policy::combat::selector::DeathKnightDisease;

const MAX_TRACKED_TARGETS: usize = 4_096;

#[derive(Default)]
pub(super) struct DeathKnightOpeners {
    attempted_by_target: BTreeMap<EntityId, u8>,
}

impl DeathKnightOpeners {
    pub(super) fn permits(&self, target: EntityId, disease: DeathKnightDisease) -> bool {
        match self.attempted_by_target.get(&target) {
            Some(&mask) => mask & bit(disease) == 0,
            None => self.attempted_by_target.len() < MAX_TRACKED_TARGETS,
        }
    }

    pub(super) fn record_queued(&mut self, target: EntityId, disease: DeathKnightDisease) {
        if self.permits(target, disease) {
            *self.attempted_by_target.entry(target).or_default() |= bit(disease);
        }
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

    #[tokio::test]
    async fn death_knight_real_quest_tick_opens_once_with_each_disease_then_continues() {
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
        let (mut engine, mut proxy) =
            super::super::tests::test_engine(Mission::quest(MissionId(1)), state);
        engine.state.pause.insert(PauseReasons::PLAYER_CONTROL);
        assert!(engine.tick_mission().await);
        assert!(proxy.try_recv().is_err());
        engine.state.pause.remove(PauseReasons::PLAYER_CONTROL);

        for spell in [45477, 45462, 45463] {
            // Advance the pacing gate; deliberately send no aura, success,
            // or rejection for either opener. Silence must not hold combat.
            engine.last_survival_action = None;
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
}
