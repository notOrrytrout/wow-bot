//! One evidence-scoped maintenance opportunity after an authoritative final reward.
use super::*;

#[derive(Clone, Copy, Debug)]
pub(super) struct QuestBatchMaintenance {
    started: Instant,
    route: Option<MovementId>,
}

impl LaneEngine {
    pub(super) fn arm_quest_batch_maintenance(&mut self, now: Instant) {
        if self.quest_batch_maintenance.is_none() && self.quest_batch_maintenance_context() {
            self.quest_batch_maintenance = Some(QuestBatchMaintenance {
                started: now,
                route: None,
            });
            self.diagnostic(
                DiagnosticStream::Transition,
                "quest_batch_maintenance_started",
                serde_json::json!({"scope":"authoritative_final_reward"}),
            );
        }
    }

    fn quest_batch_maintenance_context(&self) -> bool {
        let state = &self.state.authoritative;
        matches!(self.state.mission.intent, MissionIntent::Quest)
            && self
                .state
                .mission
                .permissions
                .contains(PermissionSet::MAINTENANCE | PermissionSet::QUEST)
            && self.state.runnable()
            && self.state.activation == ActivationStage::Act
            && state.session.in_world
            && state.quests.journal_authoritative
            && state.quests.active.is_empty()
    }

    fn finish_quest_batch_maintenance(&mut self, now: Instant, reason: &'static str) {
        let Some(window) = self.quest_batch_maintenance.take() else {
            return;
        };
        // The optional opportunity does not alter a separate quest receipt
        // or its evidence. Finishing yields immediately to ordinary work.
        self.diagnostic(
            DiagnosticStream::Transition,
            "quest_batch_maintenance_finished",
            serde_json::json!({"reason": reason, "elapsed_ms": now.saturating_duration_since(window.started).as_millis()}),
        );
    }

    /// Retire a context-invalid opportunity before ordinary movement takes over.
    /// Only stop the exact route owned by the break, never survival or a route
    /// selected later by another subsystem.
    pub(super) async fn retire_quest_batch_maintenance(&mut self, now: Instant) -> Option<bool> {
        let window = self.quest_batch_maintenance?;
        if self.quest_batch_maintenance_context() {
            return None;
        }
        let stop_owned_route = window.route.is_some_and(|owned| {
            self.pending_movement
                .as_ref()
                .is_some_and(|route| route.runtime.id == owned && route.transport.is_none())
        }) && self.state.authoritative.transport.attached != Some(true);
        self.finish_quest_batch_maintenance(now, "context_changed");
        if stop_owned_route {
            return Some(
                self.stop_active_movement_for_handoff("quest batch maintenance window closed")
                    .await
                    .driver_alive(),
            );
        }
        None
    }

    /// Use the ordinary maintenance chain while holding fresh acquisition.
    /// Safety, bag relief and global owned loot are serviced by the caller first.
    pub(super) async fn service_quest_batch_maintenance(
        &mut self,
        snapshot: &Snapshot,
        now: Instant,
    ) -> Option<bool> {
        self.quest_batch_maintenance?;
        if !self.quest_batch_maintenance_context() {
            self.finish_quest_batch_maintenance(now, "context_changed");
            return None;
        }
        let state = &snapshot.state;
        let safe = self.player_life_status() == PlayerLifeStatus::Alive
            && self.authoritative_player_id().is_some_and(|player| {
                state
                    .entities
                    .0
                    .get(&player)
                    .and_then(|entity| entity.in_combat())
                    == Some(false)
                    && state
                        .active_cast_at(player, Millis::wall_clock_now().0)
                        .is_none()
            })
            && state.control.mover.is_none()
            && !state.position.moving
            && state.transport.attached != Some(true)
            && !state.inventory.trade.open
            && !self.loot_lifecycle.blocks_open(&state.inventory)
            && wow_policy::combat::engagement::attackers(snapshot).is_empty()
            && self.pending_quest_action.is_none()
            && self.pending_accept.is_none()
            && self.pending_turn_in.is_none()
            && self.pending_giver_interaction.is_none();
        if !safe {
            self.finish_quest_batch_maintenance(now, "unsafe_or_busy");
            return None;
        }
        // Pending quest/facing evidence does not allow a second transaction.
        // Finish only the optional maintenance opportunity, leaving the
        // original receipt and physical fence under their existing owner.
        if self.pending_quest_transport.is_some() || self.pending_facing.is_some() {
            self.finish_quest_batch_maintenance(now, "other_action_pending");
            return None;
        }
        let before_action = self.next_action;
        if let Some(running) = self.tick_scheduled_maintenance(snapshot).await {
            if let Some(route) = self.pending_movement.as_ref().map(|route| route.runtime.id) {
                if let Some(window) = self.quest_batch_maintenance.as_mut() {
                    window.route = Some(route);
                }
                return Some(running);
            }
            // A dispatched service owns its own receipt, not the maintenance
            // opportunity. An unsent/unavailable service yields immediately.
            let action_sent =
                self.next_action != before_action && self.last_dispatch == DispatchOutcome::Sent;
            let physical_pending = self.pending_facing.is_some() || self.pending_dismount.is_some();
            self.finish_quest_batch_maintenance(
                now,
                if action_sent {
                    "service_dispatched"
                } else {
                    "service_deferred"
                },
            );
            return (action_sent || physical_pending || !running).then_some(running);
        }
        self.finish_quest_batch_maintenance(now, "no_viable_service");
        None
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::vendor_sale_fixture;
    use super::*;

    async fn reward(engine: &mut LaneEngine, quest: u32, giver: EntityId) {
        engine.pending_turn_in =
            Some((quest, giver, Instant::now(), QuestTurnInStep::ChooseReward));
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::QuestCompleted { quest }
                ))
                .await
        );
    }

    #[tokio::test]
    async fn batch_break_arms_once_only_after_the_authoritative_last_reward() {
        let (mut engine, _, giver, _) = vendor_sale_fixture(5);
        let quests = &mut engine.state.authoritative.quests;
        quests.journal_authoritative = true;
        quests.active.insert(101, Default::default());
        quests.active.insert(102, Default::default());
        reward(&mut engine, 101, giver).await;
        assert!(engine.quest_batch_maintenance.is_none());
        reward(&mut engine, 102, giver).await;
        let first = engine.quest_batch_maintenance.unwrap();
        reward(&mut engine, 102, giver).await;
        assert_eq!(
            engine.quest_batch_maintenance.unwrap().started,
            first.started
        );
        let (mut unknown, _, giver, _) = vendor_sale_fixture(5);
        unknown
            .state
            .authoritative
            .quests
            .active
            .insert(101, Default::default());
        reward(&mut unknown, 101, giver).await;
        assert!(unknown.quest_batch_maintenance.is_none());
    }

    #[tokio::test]
    async fn batch_break_services_existing_vendor_sale_before_releasing_follow_up() {
        let (mut engine, mut output, vendor, item_guid) = vendor_sale_fixture(5);
        engine.state.authoritative.quests.journal_authoritative = true;
        engine
            .state
            .authoritative
            .quests
            .active
            .insert(101, Default::default());
        reward(&mut engine, 101, vendor).await;
        // Explicitly establish an already-dispatched sale; new voluntary
        // maintenance must not outrank a ready follow-up.
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(
            engine
                .service_quest_batch_maintenance(&snapshot, Instant::now())
                .await,
            Some(true)
        );
        assert!(
            matches!(output.try_recv(), Ok(WorkerToProxy::Action(action)) if action.command() == &GameplayCommand::VendorSell { vendor, item: 39, item_guid, count: 1 })
        );
        assert!(engine.bag_relief_sale_pending.is_some());
        assert!(
            engine.quest_batch_maintenance.is_none(),
            "receipt stays correlated without holding optional opportunity"
        );
        assert_eq!(
            engine
                .service_quest_batch_maintenance(&snapshot, Instant::now())
                .await,
            None
        );
        assert!(
            output.try_recv().is_err(),
            "no repeated dispatch from retired optional opportunity"
        );
    }

    #[tokio::test]
    async fn batch_break_yields_to_ready_offer_after_existing_quest_receipt() {
        let (mut engine, mut output, vendor, item_guid) = vendor_sale_fixture(5);
        engine.state.authoritative.quests.journal_authoritative = true;
        engine
            .state
            .authoritative
            .quests
            .active
            .insert(101, Default::default());
        reward(&mut engine, 101, vendor).await;
        assert!(engine.quest_batch_maintenance.is_some());
        // Dispatch the actual post-reward giver probe. It owns a real,
        // correlatable quest receipt independently of the optional batch.
        engine.set_work(QuestWorkKey::AcquireQuest { quest: None });
        assert!(
            engine
                .propose_command(GameplayCommand::Interact(vendor), true)
                .await
        );
        let WorkerToProxy::Action(probe) = output.try_recv().expect("actual giver probe") else {
            panic!("expected validated giver probe");
        };
        assert_eq!(probe.command(), &GameplayCommand::Interact(vendor));
        assert!(matches!(engine.pending_quest_transport,
            Some((action, QuestLifecycleConfirmation::Giver(giver))) if action == probe.id() && giver == vendor));
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(
            engine
                .service_quest_batch_maintenance(&snapshot, Instant::now())
                .await,
            None
        );
        assert!(engine.quest_batch_maintenance.is_none());
        assert!(engine.quest_lifecycle_busy());

        // A different giver's list cannot complete this receipt.
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::QuestGiverListReceived {
                        giver: EntityId(999),
                        offer_count: 1
                    }
                ))
                .await
        );
        assert!(engine.quest_lifecycle_busy());
        assert!(engine.tick_mission().await);
        while let Ok(message) = output.try_recv() {
            assert!(
                matches!(message, WorkerToProxy::Action(action)
                if matches!(action.command(), GameplayCommand::QueryQuestGivers |
                    GameplayCommand::QueryQuest { .. } | GameplayCommand::QueryItem { .. })),
                "no second quest lifecycle or sale while the exact prior receipt remains"
            );
        }
        // An actual direct offer from the same giver settles the probe and
        // supplies the new eligible quest, without fabricating journal credit.
        assert!(
            engine
                .handle(LaneMessage::Observation(ProtocolObservation::QuestOffer {
                    giver: vendor,
                    quest: 102,
                    icon: 0,
                }))
                .await
        );
        assert!(!engine.quest_lifecycle_busy());
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        let expected = GameplayCommand::AcceptQuest {
            quest: 102,
            giver: vendor,
        };
        assert_eq!(
            engine.ready_priority_quest_command(&snapshot, Instant::now()),
            Some(expected.clone())
        );
        let route_before = engine
            .pending_movement
            .as_ref()
            .map(|route| route.runtime.id);
        assert_eq!(
            engine
                .tick_ready_quest_priority(&snapshot, Instant::now())
                .await,
            Some(true)
        );
        let mut response = output
            .try_recv()
            .expect("ready offer must dispatch or own a real movement prerequisite");
        if let WorkerToProxy::Action(stop) = &response
            && stop.command() == &GameplayCommand::StopMovement
        {
            // While the probe was pending the ordinary scheduler could
            // select an independent search route. Its exact stop must settle
            // before the new eligible in-range quest may dispatch.
            assert!(route_before.is_some());
            assert!(
                engine
                    .pending_owned_stop
                    .as_ref()
                    .is_some_and(|pending| pending.action == Some(stop.id()))
            );
            assert!(engine.pending_accept.is_none());
            let snapshot = Snapshot::from_state(&engine.state.authoritative);
            assert_eq!(
                engine
                    .tick_ready_quest_priority(&snapshot, Instant::now())
                    .await,
                None
            );
            assert!(output.try_recv().is_err());
            super::super::tests::settle_test_owned_stop(&mut engine, stop).await;
            let snapshot = Snapshot::from_state(&engine.state.authoritative);
            assert_eq!(
                engine
                    .tick_ready_quest_priority(&snapshot, Instant::now())
                    .await,
                Some(true)
            );
            response = output
                .try_recv()
                .expect("fresh offer after exact route stop");
        }
        if let WorkerToProxy::Action(turn) = &response
            && matches!(turn.command(), GameplayCommand::FaceDirection { .. })
        {
            let pending = engine
                .pending_facing
                .as_ref()
                .expect("exact quest facing prerequisite");
            assert_eq!(pending.facing_action_id, turn.id());
            assert_eq!(pending.blocked_command, expected);
            assert!(engine.pending_accept.is_none());
            assert_eq!(engine.service_quest_facing().await, None);
            assert!(output.try_recv().is_err());
            let orientation = engine.pending_facing.as_ref().unwrap().orientation;
            let position = WorldPosition {
                orientation,
                ..engine.state.authoritative.position.player.unwrap()
            };
            let client_time = engine
                .state
                .authoritative
                .position
                .client_time
                .wrapping_add(1);
            assert!(
                engine
                    .handle(LaneMessage::Observation(
                        ProtocolObservation::PlayerPosition {
                            position,
                            moving: false,
                            flags: 0,
                            client_time
                        }
                    ))
                    .await
            );
            if engine.pending_facing.is_some() {
                assert_eq!(engine.service_quest_facing().await, Some(true));
            }
            response = output
                .try_recv()
                .expect("fresh offer after actual observed heading");
        }
        assert!(
            matches!(&response, WorkerToProxy::Action(action) if action.command() == &expected),
            "new offer must win over the retired maintenance break; actual={response:?}, route_before={route_before:?}, dispatch={:?}, wait={:?}",
            engine.last_dispatch,
            engine.last_wait_reason
        );
        assert!(engine.state.authoritative.quests.offers.contains_key(&102));
        assert!(
            !engine.state.authoritative.quests.active.contains_key(&102),
            "transport acceptance is not journal credit"
        );
        assert!(engine.pending_accept.is_some());
        assert!(engine.bag_relief_sale_pending.is_none());
        assert!(
            engine
                .state
                .authoritative
                .inventory
                .instances
                .contains_key(&item_guid)
        );
        assert!(output.try_recv().is_err());
    }

    #[tokio::test]
    async fn batch_context_change_only_stops_its_own_route_and_does_not_rearm() {
        let (mut engine, mut output, giver, _) = vendor_sale_fixture(5);
        engine.state.authoritative.quests.journal_authoritative = true;
        engine
            .state
            .authoritative
            .quests
            .active
            .insert(101, Default::default());
        reward(&mut engine, 101, giver).await;
        let position = engine.state.authoritative.position.player.unwrap();
        engine.queue_vendor_detour(
            WorldPosition {
                point: Vec3::new(position.point.x + 10., position.point.y, position.point.z),
                ..position
            },
            MovementPurpose::RepairFundingVendor,
        );
        let route = engine.pending_movement.as_ref().unwrap().runtime.id;
        let window = engine.quest_batch_maintenance.as_mut().unwrap();
        window.route = Some(route);
        engine
            .state
            .authoritative
            .quests
            .active
            .insert(999, Default::default());
        assert_eq!(
            engine.retire_quest_batch_maintenance(Instant::now()).await,
            Some(true)
        );
        assert!(
            matches!(output.try_recv(), Ok(WorkerToProxy::Action(action)) if action.command() == &GameplayCommand::StopMovement)
        );
        assert!(engine.pending_movement.is_none());
        assert!(engine.quest_batch_maintenance.is_none());
        reward(&mut engine, 101, giver).await;
        assert!(engine.quest_batch_maintenance.is_none());
    }

    #[tokio::test]
    async fn batch_break_does_not_stop_a_replacement_route() {
        let (mut engine, mut output, giver, _) = vendor_sale_fixture(5);
        engine.state.authoritative.quests.journal_authoritative = true;
        engine
            .state
            .authoritative
            .quests
            .active
            .insert(101, Default::default());
        reward(&mut engine, 101, giver).await;
        let position = engine.state.authoritative.position.player.unwrap();
        engine.queue_vendor_detour(
            WorldPosition {
                point: Vec3::new(position.point.x + 10., position.point.y, position.point.z),
                ..position
            },
            MovementPurpose::RepairFundingVendor,
        );
        let old_route = engine.pending_movement.as_ref().unwrap().runtime.id;
        engine.queue_vendor_detour(
            WorldPosition {
                point: Vec3::new(position.point.x + 20., position.point.y, position.point.z),
                ..position
            },
            MovementPurpose::RepairFundingVendor,
        );
        let new_route = engine.pending_movement.as_ref().unwrap().runtime.id;
        assert_ne!(old_route, new_route);
        let window = engine.quest_batch_maintenance.as_mut().unwrap();
        window.route = Some(old_route);
        engine
            .state
            .authoritative
            .quests
            .active
            .insert(999, Default::default());
        assert_eq!(
            engine.retire_quest_batch_maintenance(Instant::now()).await,
            None
        );
        assert!(output.try_recv().is_err());
        assert_eq!(
            engine.pending_movement.as_ref().unwrap().runtime.id,
            new_route
        );
        assert!(engine.quest_batch_maintenance.is_none());
    }

    #[tokio::test]
    async fn batch_break_releases_when_journal_is_refilled_or_player_is_busy() {
        for refill in [true, false] {
            let (mut engine, mut output, giver, _) = vendor_sale_fixture(5);
            engine.state.authoritative.quests.journal_authoritative = true;
            engine
                .state
                .authoritative
                .quests
                .active
                .insert(101, Default::default());
            reward(&mut engine, 101, giver).await;
            if refill {
                engine
                    .state
                    .authoritative
                    .quests
                    .active
                    .insert(102, Default::default());
            } else {
                engine
                    .state
                    .authoritative
                    .entities
                    .0
                    .get_mut(&EntityId(1))
                    .unwrap()
                    .unit_flags = Some(0x0008_0000);
            }
            let snapshot = Snapshot::from_state(&engine.state.authoritative);
            assert_eq!(
                engine
                    .service_quest_batch_maintenance(&snapshot, Instant::now())
                    .await,
                None
            );
            assert!(engine.quest_batch_maintenance.is_none());
            assert!(output.try_recv().is_err());
        }
    }
}
