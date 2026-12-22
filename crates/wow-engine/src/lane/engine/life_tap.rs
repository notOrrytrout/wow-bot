use super::*;

#[derive(Clone, Copy, Debug)]
pub(super) struct RecoveryEvidence {
    player: EntityId,
    world_entry: StateRevision,
    revision: StateRevision,
    health: u32,
    mana: u32,
    retry_at: Instant,
}

impl RecoveryEvidence {
    fn capture(snapshot: &Snapshot, now: Instant) -> Option<Self> {
        let session = &snapshot.state.session;
        let player = EntityId(session.character_guid?);
        let entity = snapshot.state.entities.0.get(&player)?;
        Some(Self {
            player,
            world_entry: session.world_entry_revision?,
            revision: snapshot.revision,
            health: entity.health?.0,
            mana: entity.power?.0,
            retry_at: wow_policy::maintenance::retry_deadline(now),
        })
    }

    fn blocks(self, next: Self, now: Instant) -> bool {
        self.player == next.player
            && self.world_entry == next.world_entry
            && (now < self.retry_at
                || next.revision <= self.revision
                || self.health == next.health
                || self.mana == next.mana)
    }
}

impl LaneEngine {
    pub(super) async fn tick_life_tap_recovery(
        &mut self,
        snapshot: &Snapshot,
        now: Instant,
    ) -> Option<bool> {
        if !self
            .state
            .mission
            .permissions
            .contains(PermissionSet::MAINTENANCE)
            || snapshot.state.capabilities.class_id != Some(9)
        {
            return None;
        }
        let evidence = RecoveryEvidence::capture(snapshot, now)?;
        if self
            .last_life_tap
            .is_some_and(|last| last.blocks(evidence, now))
        {
            return None;
        }
        let (spell, bound) = wow_policy::combat::life_tap::best_safe_rank(
            snapshot,
            evidence.player,
            Millis::wall_clock_now().0,
        )?;
        if self
            .maintenance_retry_after
            .get(&(spell, evidence.player))
            .is_some_and(|retry| *retry > now)
        {
            return None;
        }
        let running = self
            .propose_command(
                GameplayCommand::MaintainBuff {
                    spell,
                    target: evidence.player,
                },
                false,
            )
            .await;
        self.maintenance_retry_after
            .insert((spell, evidence.player), evidence.retry_at);
        if self.last_dispatch == DispatchOutcome::Sent {
            self.last_life_tap = Some(evidence);
            self.last_maintenance_status = Some(format!("warlock_life_tap:{spell}"));
            tracing::info!(
                lane=?self.state.lane, spell, health_cost_upper_bound=bound,
                "warlock Life Tap recovery dispatched; waits for new health and mana evidence"
            );
        }
        Some(running)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_state::{AuthoritativeState, entities::EntityState};

    #[tokio::test]
    async fn life_tap_recovery_dispatches_once_until_both_resources_change() {
        let player = EntityId(7);
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.revision = StateRevision(1);
        state.session.world_entry_revision = Some(state.revision);
        state.capabilities.class_id = Some(9);
        state.capabilities.spells.extend([1454, 1455]);
        state.auras.by_entity.insert(player, Default::default());
        state.position.player = Some(WorldPosition::default());
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: wow_state::entities::EntityKind::Player,
                health: Some((300, 400)),
                power: Some((30, 200)),
                power_type: Some(0),
                level: Some(16),
                unit_flags: Some(0),
                mount_display_id: Some(0),
                shapeshift_form: Some(0),
                ..Default::default()
            },
        );
        let mut engine = super::super::tests::test_engine(Mission::quest(MissionId(1)), state).0;
        let (proxy_tx, mut proxy) = mpsc::channel(4);
        engine.proxy = proxy_tx;
        assert!(engine.tick_maintenance().await.unwrap());
        let WorkerToProxy::Action(action) = proxy.try_recv().expect("Life Tap action") else {
            panic!("expected a typed maintenance cast");
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::MaintainBuff {
                spell: 1454,
                target: player
            }
        );
        let now = Instant::now() + Duration::from_secs(6);
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_life_tap_recovery(&snapshot, now).await, None);
        let mut state = snapshot.state;
        state.revision = state.revision.next();
        state.entities.0.get_mut(&player).unwrap().power = Some((60, 200));
        assert_eq!(
            engine
                .tick_life_tap_recovery(&Snapshot::from_state(&state), now)
                .await,
            None
        );
        state.revision = state.revision.next();
        state.entities.0.get_mut(&player).unwrap().health = Some((260, 400));
        assert_eq!(
            engine
                .tick_life_tap_recovery(&Snapshot::from_state(&state), now)
                .await,
            None,
            "confirmed debit leaves insufficient health for another tap",
        );
        state.revision = state.revision.next();
        state.entities.0.get_mut(&player).unwrap().health = Some((301, 400));
        engine.state.authoritative = state;
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(
            engine.tick_life_tap_recovery(&snapshot, now).await,
            Some(true)
        );
        assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(_))));
    }
}
