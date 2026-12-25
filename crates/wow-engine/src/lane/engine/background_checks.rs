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

    /// Only replaceable foreground movement/heading and optional travel casts
    /// use nonblocking admission. A full channel is not a closed transport and
    /// does not authorize a pending action or a physical progress claim. Other
    /// actions retain existing delivery semantics (especially recovery stops).
    pub(super) async fn queue_validated_proxy_action(
        &self,
        action: SendableAction,
    ) -> ProxyQueueResult {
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
