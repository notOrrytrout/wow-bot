use super::*;

#[derive(Clone, Copy, Debug)]
pub(super) struct Attempt {
    revision: StateRevision,
    mana: u32,
    spell: u32,
    prior_cooldown: Option<u64>,
}

impl LaneEngine {
    pub(super) async fn tick_mage_mana_gem(
        &mut self,
        snapshot: &Snapshot,
        _now: Instant,
    ) -> Option<bool> {
        if snapshot.state.capabilities.class_id != Some(8)
            || !self.state.runnable()
            || self.state.activation != ActivationStage::Act
            || !self
                .state
                .mission
                .permissions
                .contains(PermissionSet::MAINTENANCE)
            || self.pending_movement.is_some()
            || self.active_player_recovery.is_some()
        {
            return None;
        }
        let player = EntityId(snapshot.state.session.character_guid?);
        let mana = snapshot.state.entities.0.get(&player)?.power?.0;
        let wall_ms = Millis::wall_clock_now().0;
        if self
            .mage_mana_gem_attempts
            .get(&player)
            .is_some_and(|last| {
                let reported = snapshot
                    .state
                    .capabilities
                    .spell_cooldowns
                    .get(&last.spell)
                    .copied();
                snapshot.revision <= last.revision
                    || last.mana == mana
                    || !reported
                        .is_some_and(|ready| Some(ready) != last.prior_cooldown && ready <= wall_ms)
            })
        {
            // A changed mana value alone is not proof that the category is ready.
            // Proceed only on new authoritative cooldown evidence for the used
            // spell; no local timer fabricates readiness.
            return None;
        }
        let gem = wow_policy::combat::mana_gem::select(snapshot, player, wall_ms)?;
        let running = self
            .propose_command(
                GameplayCommand::UseItemInstance {
                    item: gem.item,
                    item_guid: gem.instance.guid,
                    backpack_slot: gem.instance.backpack_slot,
                    spell: gem.spell,
                    target: Some(player),
                    cast_count: 0,
                },
                false,
            )
            .await;
        if self.last_dispatch == DispatchOutcome::Sent {
            // A local send is only an attempt, never a claim of mana gain.
            // Keep the category lockout across transfers, as the server does.
            self.mage_mana_gem_attempts.insert(
                player,
                Attempt {
                    revision: snapshot.revision,
                    mana,
                    spell: gem.spell,
                    prior_cooldown: snapshot
                        .state
                        .capabilities
                        .spell_cooldowns
                        .get(&gem.spell)
                        .copied(),
                },
            );
            self.last_maintenance_status = Some(format!("mage_mana_gem_attempt:{}", gem.item));
            tracing::info!(lane=?self.state.lane, item=gem.item, spell=gem.spell, "mage mana gem use dispatched; waits for new mana evidence");
        }
        Some(running)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_state::{
        AuthoritativeState,
        entities::{EntityKind, EntityState},
        inventory::{InventoryItemInstance, ItemTemplateMetadata},
    };

    fn mage() -> AuthoritativeState {
        let player = EntityId(7);
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.revision = StateRevision(1);
        state.session.world_entry_revision = Some(state.revision);
        state.capabilities.class_id = Some(8);
        state.auras.by_entity.insert(player, Default::default());
        state.position.player = Some(WorldPosition::default());
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                health: Some((300, 300)),
                power: Some((20, 100)),
                power_type: Some(0),
                level: Some(80),
                unit_flags: Some(0),
                mount_display_id: Some(0),
                ..Default::default()
            },
        );
        state.inventory.instances_authoritative = true;
        state.inventory.instances.insert(
            EntityId(8),
            InventoryItemInstance {
                item: 33312,
                guid: EntityId(8),
                backpack_slot: 23,
                count: 1,
            },
        );
        state.inventory.item_metadata.insert(
            33312,
            ItemTemplateMetadata {
                name: "Mana Sapphire".into(),
                use_spell_id: 42987,
                required_level: 77,
                ..Default::default()
            },
        );
        state
    }

    #[tokio::test]
    async fn mage_mana_gem_waits_for_fresh_mana_after_dispatch_across_world_scope() {
        let player = EntityId(7);
        let (mut engine, mut proxy) =
            super::super::tests::test_engine(Mission::quest(MissionId(1)), mage());
        engine.state.pause.insert(PauseReasons::PLAYER_CONTROL);
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(
            engine.tick_mage_mana_gem(&snapshot, Instant::now()).await,
            None
        );
        engine.state.pause.remove(PauseReasons::PLAYER_CONTROL);
        assert!(engine.tick_maintenance().await.unwrap());
        let WorkerToProxy::Action(action) = proxy.try_recv().expect("mana gem action") else {
            panic!("expected a typed mana gem use");
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::UseItemInstance {
                item: 33312,
                item_guid: EntityId(8),
                backpack_slot: 23,
                spell: 42987,
                target: Some(player),
                cast_count: 0,
            }
        );
        let now = Instant::now();
        let mut state = snapshot.state;
        state.revision = state.revision.next();
        state.session.world_entry_revision = Some(state.revision);
        assert_eq!(
            engine
                .tick_mage_mana_gem(
                    &Snapshot::from_state(&state),
                    now + Duration::from_secs(121)
                )
                .await,
            None,
            "a newer world revision alone must not replay identical mana on silence"
        );
        state.revision = state.revision.next();
        state.entities.0.get_mut(&player).unwrap().power = Some((10, 100));
        engine.state.authoritative = state;
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_mage_mana_gem(&snapshot, now).await, None);
        assert_eq!(
            engine
                .tick_mage_mana_gem(&snapshot, now + Duration::from_secs(86400))
                .await,
            None,
            "elapsed time and changed mana cannot prove category readiness"
        );
        engine
            .state
            .authoritative
            .capabilities
            .spell_cooldowns
            .insert(42987, Millis::wall_clock_now().0);
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_mage_mana_gem(&snapshot, now).await, Some(true));
        assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(_))));
    }

    #[tokio::test]
    async fn mage_mana_gem_never_displaces_existing_drink_recovery() {
        let mut state = mage();
        state.inventory.instances.insert(
            EntityId(9),
            InventoryItemInstance {
                item: 101,
                guid: EntityId(9),
                backpack_slot: 24,
                count: 1,
            },
        );
        state.inventory.item_metadata.insert(
            101,
            ItemTemplateMetadata {
                name: "Conjured Water".into(),
                item_class: 0,
                subclass: 5,
                use_spell_id: 201,
                required_level: 1,
                ..Default::default()
            },
        );
        let (mut engine, mut proxy) =
            super::super::tests::test_engine(Mission::quest(MissionId(1)), state);
        assert!(engine.tick_maintenance().await.unwrap());
        let WorkerToProxy::Action(action) = proxy.try_recv().expect("drink action") else {
            panic!("expected typed drink use");
        };
        assert!(matches!(
            action.command(),
            GameplayCommand::UseItemInstance { item: 101, .. }
        ));
        assert!(engine.mage_mana_gem_attempts.is_empty());
    }
}
