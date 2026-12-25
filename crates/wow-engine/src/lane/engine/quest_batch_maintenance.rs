//! A single bounded maintenance window after an authoritative final reward.
use super::*;

const QUEST_BATCH_MAINTENANCE_WINDOW: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug)]
pub(super) struct QuestBatchMaintenance {
    started: Instant,
    deadline: Instant,
    route: Option<MovementId>,
}

impl LaneEngine {
    pub(super) fn arm_quest_batch_maintenance(&mut self, now: Instant) {
        if self.quest_batch_maintenance.is_none() && self.quest_batch_maintenance_context() {
            self.quest_batch_maintenance = Some(QuestBatchMaintenance {
                started: now,
                deadline: now + QUEST_BATCH_MAINTENANCE_WINDOW,
                route: None,
            });
            self.diagnostic(
                DiagnosticStream::Transition,
                "quest_batch_maintenance_started",
                serde_json::json!({"window_ms": QUEST_BATCH_MAINTENANCE_WINDOW.as_millis()}),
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
        // This timestamp is the local probe's timeout, not server evidence.
        // Pause it only for the elapsed bounded maintenance window. Entity
        // removal or a real offer still cancels the probe normally, and the
        // ordinary scheduler still revalidates current interaction range.
        if let Some((_, at)) = self.follow_up.as_mut() {
            let paused = now
                .min(window.deadline)
                .saturating_duration_since(window.started);
            if *at <= window.started {
                *at = at.checked_add(paused).unwrap_or(now).min(now);
            }
        }
        // Yield one normal scheduler opportunity instead of immediately
        // reopening the same maintenance work after the break expires.
        self.last_maintenance_tick = Some(now);
        self.diagnostic(
            DiagnosticStream::Transition,
            "quest_batch_maintenance_finished",
            serde_json::json!({"reason": reason, "elapsed_ms": now.saturating_duration_since(window.started).as_millis()}),
        );
    }

    /// Retire an invalid or expired break before ordinary movement takes over.
    /// Only stop the exact route owned by the break, never survival or a route
    /// selected later by another subsystem.
    pub(super) async fn expire_quest_batch_maintenance(&mut self, now: Instant) -> Option<bool> {
        let window = self.quest_batch_maintenance?;
        if now < window.deadline && self.quest_batch_maintenance_context() {
            return None;
        }
        let stop_owned_route = window.route.is_some_and(|owned| {
            self.pending_movement
                .as_ref()
                .is_some_and(|route| route.runtime.id == owned && route.transport.is_none())
        }) && self.state.authoritative.transport.attached != Some(true);
        self.finish_quest_batch_maintenance(now, "expired_or_context_changed");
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
        let window = self.quest_batch_maintenance?;
        if now >= window.deadline || !self.quest_batch_maintenance_context() {
            self.finish_quest_batch_maintenance(now, "expired_or_context_changed");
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
        // The reward observation can precede its action-transport receipt.
        // Let existing facing/transport lifecycles settle instead of issuing
        // unrelated transactions in the meantime; the same deadline bounds this wait.
        if self.pending_quest_transport.is_some() || self.pending_facing.is_some() {
            return Some(true);
        }
        // Ignore quest-action pacing: the last reward is exactly what owns this
        // break. Preserve existing maintenance pacing and all service guards.
        if self
            .last_maintenance_tick
            .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(2))
        {
            return Some(true);
        }
        if let Some(running) = self.tick_scheduled_maintenance(snapshot).await {
            if let Some(window) = self.quest_batch_maintenance.as_mut() {
                window.route = self.pending_movement.as_ref().map(|route| route.runtime.id);
            }
            return Some(running);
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
            engine.quest_batch_maintenance.unwrap().deadline,
            first.deadline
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
        engine.last_quest_step = Some(Instant::now());
        assert!(
            !engine.maintenance_eligible(),
            "ordinary post-quest pacing blocks maintenance"
        );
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
        assert!(engine.tick_mission().await);
        assert!(
            output.try_recv().is_err(),
            "active sale receipt owns the lane before ready follow-up"
        );
        assert!(engine.quest_batch_maintenance.is_some());
        assert!(engine.follow_up.is_some());
        // Confirm the ordinary shared sale and advance the local service clock.
        engine
            .state
            .authoritative
            .inventory
            .instances
            .remove(&item_guid);
        engine.state.authoritative.inventory.money += 1;
        engine.last_quest_step = Some(Instant::now() - Duration::from_secs(3));
        engine.last_maintenance_tick = Some(Instant::now() - Duration::from_secs(3));
        // The original five-second follow-up timeout is paused for this break.
        let window = engine.quest_batch_maintenance.as_mut().unwrap();
        window.started -= Duration::from_secs(8);
        engine.follow_up.as_mut().unwrap().1 = window.started;
        assert!(engine.tick_mission().await);
        assert!(
            matches!(output.try_recv(), Ok(WorkerToProxy::Action(action)) if action.command() == &GameplayCommand::Interact(vendor))
        );
        assert!(engine.quest_batch_maintenance.is_none());
        assert!(engine.follow_up.is_none());
        assert!(engine.bag_relief_sale_pending.is_none());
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
        assert!(
            engine
                .handle(LaneMessage::Observation(ProtocolObservation::QuestOffer {
                    giver: vendor,
                    quest: 102,
                    icon: 0
                }))
                .await
        );
        engine.last_quest_step = None;
        // An outstanding receipt from the turn-in must not start a new action.
        engine.pending_quest_transport = Some((
            ActionId(999),
            QuestLifecycleConfirmation::TurnIn(101, vendor, QuestTurnInStep::ChooseReward),
        ));
        assert!(engine.tick_mission().await);
        assert!(output.try_recv().is_err());
        assert!(engine.quest_batch_maintenance.is_some());
        engine.pending_quest_transport = None;
        assert!(engine.tick_mission().await);
        assert!(
            matches!(output.try_recv(), Ok(WorkerToProxy::Action(action)) if action.command() == &GameplayCommand::AcceptQuest { quest: 102, giver: vendor })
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
    async fn batch_break_deadline_only_stops_its_own_route_and_does_not_rearm() {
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
        window.deadline = Instant::now() - Duration::from_millis(1);
        assert_eq!(
            engine.expire_quest_batch_maintenance(Instant::now()).await,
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
        window.deadline = Instant::now() - Duration::from_millis(1);
        assert_eq!(
            engine.expire_quest_batch_maintenance(Instant::now()).await,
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
