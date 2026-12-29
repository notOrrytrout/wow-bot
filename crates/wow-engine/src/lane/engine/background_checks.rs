//! Event-triggered priority checks share the serialized mission scheduler.
//! They request a wake, never own an action or a second mutable world state.
use super::*;
use wow_policy::risk::ground_effects::{
    GroundEffectRisk, observed_hostile_ground_effects_from_state,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum BackgroundWake {
    Life,
    Environment,
    DirectThreat(EntityId),
    UrgentMaintenance,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ProxyQueueResult {
    Sent,
    Backpressure,
    Closed,
}

impl LaneEngine {
    /// Same contextual maintenance predicate for the periodic mission tick
    /// and authoritative inventory changes. Do not invent a group policy.
    pub(super) fn urgent_quest_movement_maintenance_due(&self, snapshot: &Snapshot) -> bool {
        self.pending_movement.as_ref().is_some_and(|movement| {
            movement.resume_origin == PlanOrigin::SystemPolicy
                && matches!(movement.purpose, MovementPurpose::SearchArea | MovementPurpose::ApproachGroundedTarget | MovementPurpose::FrostmaneExploration)
                && matches!(movement.work.key, QuestWorkKey::TravelToObjective { quest, .. } | QuestWorkKey::CombatObjective { quest, .. } | QuestWorkKey::InteractObjective { quest, .. } | QuestWorkKey::CollectItem { quest, .. } | QuestWorkKey::TurnIn { quest } if quest != 0)
        }) && self.urgent_maintenance_safe(snapshot)
            && (self.bag_relief_actionable(snapshot, Instant::now())
                || (wow_policy::maintenance::equipment_needs_repair(snapshot.state.inventory.equipment_condition)
                    && self.repair_retry_after.is_none_or(|deadline| Instant::now() >= deadline)
                    && self.repair_funding.is_none()))
    }

    /// Evaluate current reduced observations in the same order as the mission
    /// guards. Only relevant changes wake early; the periodic tick remains the
    /// safety fallback. The mission tick revalidates the chosen work, including
    /// shared ownership, group and permission rules.
    pub(super) fn background_wake(
        &self,
        prior_life: PlayerLifeStatus,
        newly_targeting_unit: Option<EntityId>,
        environmental_update: bool,
        inventory_update: bool,
    ) -> Option<BackgroundWake> {
        let state = &self.state.authoritative;
        if !self.state.runnable()
            || self.state.activation != ActivationStage::Act
            || !state.session.in_world
            || self.world_transfer_held
        {
            return None;
        }
        let life = self.player_life_status();
        let voluntary_foreground = self
            .pending_movement
            .as_ref()
            .is_some_and(|movement| !movement.purpose.recovery())
            || self.pending_quest_action.is_some()
            || self.active_player_recovery.is_some()
            || self.pending_debug.is_some()
            || self.pending_travel_preparation.is_some()
            || self.pending_facing.is_some()
            || self.pending_dismount.is_some();
        if life != prior_life
            && life.requires_recovery()
            && (voluntary_foreground || self.pending_movement.is_some())
        {
            return Some(BackgroundWake::Life);
        }
        if life != PlayerLifeStatus::Alive {
            return None;
        }
        if environmental_update
            && voluntary_foreground
            && state.control.mover.is_none()
            && state.transport.attached != Some(true)
            && state.position.player.is_some_and(|position| {
                observed_hostile_ground_effects_from_state(state, Millis::wall_clock_now().0)
                    .position_risk(position)
                    == GroundEffectRisk::Intersects
            })
        {
            return Some(BackgroundWake::Environment);
        }
        if let Some(attacker) = newly_targeting_unit
            && wow_policy::combat::engagement::is_attacking_player_or_group(
                &Snapshot::from_state(state),
                attacker,
            )
        {
            return Some(BackgroundWake::DirectThreat(attacker));
        }
        if inventory_update
            && self.pending_movement.is_some()
            && self.urgent_quest_movement_maintenance_due(&Snapshot::from_state(state))
        {
            return Some(BackgroundWake::UrgentMaintenance);
        }
        None
    }

    /// Replaceable foreground movement/heading stays nonblocking. Ordinary
    /// SystemPolicy actions wait at most one movement interval for a permit.
    /// A full channel is not closed, and does not authorize a receipt or
    /// progress claim. Scoped owned stops use the same bounded permit; their
    /// physical obligation stays with the lane until exact stop evidence.
    pub(super) async fn queue_validated_proxy_action(
        &self,
        action: SendableAction,
    ) -> ProxyQueueResult {
        let action = if action.command() == &GameplayCommand::StopMovement
            && let Some(stop) = self.pending_owned_stop.as_ref()
            && stop.same_physical_scope(&self.state)
            && let (Some(player), Some(map)) = (stop.handoff.character, stop.handoff.map)
        {
            action.with_owned_stop_scope(wow_domain::OwnedStopScope {
                player: EntityId(player),
                map,
            })
        } else {
            action
        };
        let replaceable = action.origin() == PlanOrigin::SystemPolicy
            && match action.command() {
                GameplayCommand::MoveTo(_) | GameplayCommand::FaceDirection { .. } => true,
                GameplayCommand::Cast {
                    spell,
                    target: None,
                } => {
                    TRAVEL_FORM_SPELL_IDS.contains(spell)
                        || wow_policy::combat::spells::mount_spell_ids().contains(spell)
                }
                _ => false,
            };
        if replaceable {
            let id = action.id();
            match self.proxy.try_send(WorkerToProxy::Action(action)) {
                Ok(()) => ProxyQueueResult::Sent,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    self.diagnostic(DiagnosticStream::Transition, "foreground_action_backpressure", serde_json::json!({"action_id":id,"pending_lane_messages":self.rx.len(),"queue_capacity":self.proxy.capacity()}));
                    ProxyQueueResult::Backpressure
                }
                Err(mpsc::error::TrySendError::Closed(_)) => ProxyQueueResult::Closed,
            }
        } else if (action.origin() == PlanOrigin::SystemPolicy
            && !matches!(action.command(), GameplayCommand::StopMovement))
            || action.owned_stop_scope().is_some()
        {
            let id = action.id();
            match self.proxy.try_reserve() {
                Ok(permit) => {
                    permit.send(WorkerToProxy::Action(action));
                    ProxyQueueResult::Sent
                }
                Err(mpsc::error::TrySendError::Closed(_)) => ProxyQueueResult::Closed,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    match tokio::time::timeout(MOVEMENT_STEP_INTERVAL, self.proxy.reserve()).await {
                        Ok(Ok(permit))
                            if self.state.runnable()
                                && action.stamp() == self.state.stamp()
                                && self.rx.is_empty() =>
                        {
                            permit.send(WorkerToProxy::Action(action));
                            ProxyQueueResult::Sent
                        }
                        Ok(Err(_)) => ProxyQueueResult::Closed,
                        // The reserved permit was not sent, or the wait timed out.
                        // A queued lane message must get its authority check first.
                        _ => {
                            self.diagnostic(DiagnosticStream::Transition, "ordinary_action_backpressure", serde_json::json!({"action_id":id,"pending_lane_messages":self.rx.len(),"queue_capacity":self.proxy.capacity()}));
                            ProxyQueueResult::Backpressure
                        }
                    }
                }
            }
        } else if self.proxy.send(WorkerToProxy::Action(action)).await.is_ok() {
            ProxyQueueResult::Sent
        } else {
            ProxyQueueResult::Closed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::vendor_sale_fixture;
    use super::*;

    fn queue_quest(engine: &mut LaneEngine) -> QuestWorkRuntime {
        let mut destination = engine.state.authoritative.position.player.unwrap();
        destination.point.x += 30.;
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 77,
            objective: 0,
            destination,
        });
        engine.queue_world_movement(
            destination,
            5.,
            None,
            PlanOrigin::SystemPolicy,
            work.clone(),
            MovementPurpose::SearchArea,
        );
        work
    }

    #[test]
    fn background_priorities_respect_current_authority_and_context() {
        let (mut engine, _, _, _) = vendor_sale_fixture(0);
        queue_quest(&mut engine);
        assert_eq!(
            engine.background_wake(PlayerLifeStatus::Alive, None, false, true),
            Some(BackgroundWake::UrgentMaintenance)
        );
        let attacker = EntityId(99);
        engine.state.authoritative.entities.0.insert(
            attacker,
            wow_state::entities::EntityState {
                id: attacker,
                kind: wow_state::entities::EntityKind::Unit,
                position: engine.state.authoritative.position.player,
                health: Some((100, 100)),
                hostile: true,
                target: Some(EntityId(1)),
                unit_flags: Some(0x0008_0000),
                ..Default::default()
            },
        );
        assert_eq!(
            engine.background_wake(PlayerLifeStatus::Alive, Some(attacker), false, true),
            Some(BackgroundWake::DirectThreat(attacker))
        );
        let position = engine.state.authoritative.position.player.unwrap();
        let field = EntityId(101);
        engine.state.authoritative.entities.0.insert(
            field,
            wow_state::entities::EntityState {
                id: field,
                position: Some(position),
                ground_effect: Some(Box::new(
                    wow_state::ground_effects::GroundEffectObservation {
                        caster: attacker,
                        spell_id: 5740,
                        position,
                        radius_yards: 5.,
                        damage: None,
                        ticks: None,
                        server_cast_time_ms: None,
                        observed_at_ms: Millis::wall_clock_now().0,
                        expires_at_ms: None,
                    },
                )),
                ..Default::default()
            },
        );
        assert_eq!(
            engine.background_wake(PlayerLifeStatus::Alive, Some(attacker), true, true),
            Some(BackgroundWake::Environment)
        );
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .health = Some((0, 100));
        assert_eq!(
            engine.background_wake(PlayerLifeStatus::Alive, Some(attacker), false, true),
            Some(BackgroundWake::Life)
        );
        engine.state.pause.insert(PauseReasons::PLAYER_CONTROL);
        assert_eq!(
            engine.background_wake(PlayerLifeStatus::Alive, Some(attacker), true, true),
            None
        );
        engine.state.pause.remove(PauseReasons::PLAYER_CONTROL);
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .health = Some((100, 100));
        engine.state.authoritative.entities.0.remove(&attacker);
        engine.state.authoritative.group.lifecycle = wow_state::group::GroupLifecycle::Active;
        assert_eq!(
            engine.background_wake(PlayerLifeStatus::Alive, None, false, true),
            None
        );
    }

    #[tokio::test]
    async fn ordinary_proxy_admission_is_bounded_and_never_arms_unsent_sale() {
        let (mut engine, mut out, vendor, _) = vendor_sale_fixture(5);
        let capacity = engine.proxy.capacity();
        for item in 1000..1000 + capacity as u32 {
            assert!(
                engine
                    .propose_command(GameplayCommand::QueryItem { item }, false)
                    .await
            );
            assert_eq!(engine.last_dispatch, DispatchOutcome::Sent);
        }
        assert_eq!(engine.proxy.capacity(), 0);
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(2),
                engine.tick_vendor_sales(&snapshot, VendorSalePurpose::Nearby(vendor))
            )
            .await
            .expect("ordinary queue must yield"),
            Some(true)
        );
        assert_eq!(engine.last_dispatch, DispatchOutcome::Rejected);
        assert!(engine.bag_relief_sale_pending.is_none());
        for _ in 0..capacity {
            assert!(
                matches!(out.try_recv(), Ok(WorkerToProxy::Action(action)) if matches!(action.command(), GameplayCommand::QueryItem { .. }))
            );
        }
        assert!(out.try_recv().is_err(), "no deferred implicit send");
        assert!(
            engine
                .propose_command(GameplayCommand::QueryItem { item: 2000 }, false)
                .await
        );
        assert_eq!(engine.last_dispatch, DispatchOutcome::Sent);
        assert!(
            matches!(out.try_recv(), Ok(WorkerToProxy::Action(action)) if action.command() == &GameplayCommand::QueryItem { item: 2000 })
        );
        drop(out);
        assert!(
            !engine
                .propose_command(GameplayCommand::QueryItem { item: 2001 }, false)
                .await
        );
        assert_eq!(engine.last_dispatch, DispatchOutcome::TransportClosed);
    }

    #[tokio::test]
    async fn delayed_ordinary_proxy_permit_yields_to_pending_lane_authority_message() {
        let (mut engine, mut out, _, _) = vendor_sale_fixture(5);
        let (lane_tx, lane_rx) = mpsc::channel(1);
        engine.rx = lane_rx;
        let capacity = engine.proxy.capacity();
        for item in 1000..1000 + capacity as u32 {
            assert!(
                engine
                    .propose_command(GameplayCommand::QueryItem { item }, false)
                    .await
            );
        }
        // A lane message not yet reduced prevents delayed ordinary permission
        // from being used on the old snapshot.
        lane_tx
            .send(LaneMessage::Observation(ProtocolObservation::Money {
                copper: 500,
            }))
            .await
            .unwrap();
        let (running, drained) = tokio::join!(
            engine.propose_command(GameplayCommand::QueryItem { item: 2000 }, false),
            out.recv()
        );
        assert!(running);
        assert!(drained.is_some());
        assert_eq!(engine.last_dispatch, DispatchOutcome::Rejected);
        for _ in 1..capacity {
            assert!(
                matches!(out.try_recv(), Ok(WorkerToProxy::Action(action)) if matches!(action.command(), GameplayCommand::QueryItem { .. }))
            );
        }
        assert!(
            out.try_recv().is_err(),
            "delayed permit never sent stale work"
        );
    }

    #[tokio::test]
    async fn observed_full_bags_preempt_without_waiting_and_preserve_semantic_focus() {
        let (mut engine, mut proxy, _, _) = vendor_sale_fixture(1);
        let work = queue_quest(&mut engine);
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::InventoryFreeSlots { count: 0 }
                ))
                .await
        );
        assert!(engine.pending_movement.is_none());
        assert_eq!(
            engine.current_work.as_ref().map(|work| work.id),
            Some(work.id)
        );
        assert!(
            matches!(proxy.try_recv(),Ok(WorkerToProxy::Action(action)) if action.command()==&GameplayCommand::StopMovement)
        );
    }
}
