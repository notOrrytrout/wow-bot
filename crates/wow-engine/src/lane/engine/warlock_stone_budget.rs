//! Fence optional expenditures until authoritative totals reflect the
//! outstanding cost. Never lower the observed inventory or gate pet summons.
use wow_domain::ActionId;

#[derive(Default)]
pub(super) struct StoneBudget {
    pending: Option<(ActionId, u32, bool)>,
}

impl StoneBudget {
    pub(super) fn record_spend(&mut self, action: ActionId, observed_count: u32, cost: u32) {
        if cost != 0 {
            self.pending = observed_count
                .checked_sub(cost)
                .map(|expected| (action, expected, false));
        }
    }

    pub(super) fn transport_result(&mut self, action: ActionId, accepted: bool) {
        if let Some((pending, _, previously_accepted)) = self.pending.as_mut()
            && *pending == action
            && !*previously_accepted
        {
            if accepted {
                *previously_accepted = true;
            } else {
                self.pending = None;
            }
        }
    }

    pub(super) fn observe_count(&mut self, observed_count: Option<u32>) -> bool {
        if let Some((_, expected, _)) = self.pending {
            if observed_count.is_none_or(|count| count > expected) {
                return false;
            }
            self.pending = None;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn maintenance_waits_for_shared_shard_evidence_then_uses_a_new_surplus() {
        use super::super::{super::LaneMessage, tests::test_engine};
        use wow_control_proto::WorkerToProxy;
        use wow_domain::{EntityId, GameplayCommand, Mission, MissionId, WorldPosition};
        use wow_policy::maintenance::SOUL_SHARD;
        use wow_state::{
            AuthoritativeState, ProtocolObservation,
            entities::{EntityKind, EntityState},
        };

        let mut state = AuthoritativeState::default();
        let player = EntityId(7);
        let pet = EntityId(8);
        let pos = WorldPosition::default();
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.position.player = Some(pos);
        state.capabilities.class_id = Some(9);
        state.capabilities.specialization_tree = Some(0);
        state.capabilities.spells.extend([697, 6202, 20752]);
        state.auras.by_entity.entry(player).or_default();
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                position: Some(pos),
                health: Some((5000, 5000)),
                power_type: Some(0),
                power: Some((5000, 5000)),
                base_health: Some(5000),
                base_mana: Some(5000),
                power_cost_modifiers: Some([0; 7]),
                power_cost_multipliers: Some([0.0; 7]),
                unit_flags: Some(0),
                mount_display_id: Some(0),
                shapeshift_form: Some(0),
                aura_state: Some(0),
                ..Default::default()
            },
        );
        state.pet.control_known = true;
        state.pet.guid = Some(pet);
        state.entities.0.insert(
            pet,
            EntityState {
                id: pet,
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        state.inventory.totals_authoritative = true;
        state.inventory.instances_authoritative = true;
        state.inventory.items.insert(SOUL_SHARD, 2);

        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), state);
        assert_eq!(engine.tick_maintenance().await, Some(true));
        assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &GameplayCommand::MaintainBuff { spell: 6202, target: player }));

        // With the same old total, the other spell's unused retry slot is
        // not permission to spend the shard again.
        assert_eq!(engine.tick_maintenance().await, None);
        assert!(proxy.try_recv().is_err());
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::InventoryCount {
                        item: SOUL_SHARD,
                        count: 1,
                    }
                ))
                .await
        );
        assert_eq!(engine.tick_maintenance().await, None);
        assert!(proxy.try_recv().is_err());
        // Spending a shard alone is not evidence that a healthstone exists.
        // Observe the resulting actual carried item before selecting soulstone.
        engine.state.authoritative.inventory.item_metadata.insert(
            5511,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Lesser Healthstone".into(),
                use_spell_id: 23469,
                ..Default::default()
            },
        );
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::InventoryInstances {
                        items: vec![wow_state::inventory::InventoryItemInstance {
                            item: 5511,
                            guid: EntityId(91),
                            count: 1,
                            backpack_slot: 23
                        }]
                    }
                ))
                .await
        );
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::InventoryCount {
                        item: SOUL_SHARD,
                        count: 2,
                    }
                ))
                .await
        );
        assert_eq!(engine.tick_maintenance().await, Some(true));
        assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &GameplayCommand::MaintainBuff { spell: 20752, target: player }));
    }

    #[test]
    fn pending_optional_spend_requires_observed_decrease_and_not_a_retry_timer() {
        let mut budget = StoneBudget::default();
        assert!(budget.observe_count(Some(2)));
        budget.record_spend(ActionId(1), 2, 1);
        budget.transport_result(ActionId(2), false);
        budget.transport_result(ActionId(1), true);
        budget.transport_result(ActionId(1), false);
        assert!(!budget.observe_count(Some(2)));
        for observed in [Some(2), None, Some(3), Some(2)] {
            assert!(!budget.observe_count(observed));
        }
        assert!(budget.observe_count(Some(1)));
        assert!(budget.observe_count(Some(2)));
        budget.record_spend(ActionId(2), 2, 0);
        budget.record_spend(ActionId(3), 2, 1);
        assert!(!budget.observe_count(Some(2)));
        budget.transport_result(ActionId(3), false);
        assert!(budget.observe_count(Some(2)));
    }
}
