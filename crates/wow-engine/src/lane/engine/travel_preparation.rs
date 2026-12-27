//! Task-owned travel ability preparation. Queue acceptance is not activation.
use super::*;
use wow_navigation::LocomotionMode;
use wow_policy::travel::{
    TravelAbilityKind, TravelAction, TravelContext, ready_travel_ability, select_travel_action,
    surface_safety,
};

const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(5);
const LOCAL_REJECTION_TTL: Duration = Duration::from_secs(120);
const LOCAL_REJECTION_RADIUS: f32 = 8.0;
const MAX_LOCAL_REJECTIONS: usize = 32;
// The WotLK server's SPELL_FAILED_ONLY_OUTDOORS result. The proxy has already
// correlated the cast failure with the bot's spell and cast count.
const ONLY_OUTDOORS: u8 = 93;

#[derive(Clone, Copy, Debug)]
pub(super) struct PendingTravelPreparation {
    movement: MovementId,
    work: QuestWorkId,
    destination: WorldPosition,
    stamp: ValidityStamp,
    player: EntityId,
    origin: WorldPosition,
    action: ActionId,
    kind: TravelAbilityKind,
    spell: u32,
    deadline: Instant,
    rejected: bool,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct LocalTravelRejection {
    player: EntityId,
    spell: u32,
    origin: WorldPosition,
    until: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PreparationDecision {
    Continue,
    Wait,
    TransportClosed,
}

impl PendingTravelPreparation {
    fn matches(&self, engine: &LaneEngine, movement: &PendingMovement) -> bool {
        let current = engine.state.stamp();
        self.movement == movement.runtime.id
            && self.work == movement.work.id
            && self.destination == movement.destination
            && self.stamp.mission == current.mission
            && self.stamp.permission == current.permission
            && self.stamp.worker == current.worker
            && self.stamp.ownership == current.ownership
            && self.stamp.movement == current.movement
            && Some(self.player) == engine.authoritative_player_id()
            && engine.state.authoritative.session.in_world
            && engine.state.runnable()
            && engine.state.activation == ActivationStage::Act
            && !engine.world_transfer_held
            && engine.active_mover_position().is_some_and(|position| {
                position.map == self.origin.map
                    && position.point.distance(self.origin.point) <= LOCAL_REJECTION_RADIUS
            })
    }
}

impl LaneEngine {
    pub(super) fn clear_travel_preparation(&mut self) {
        self.pending_travel_preparation = None;
    }

    pub(super) fn clear_travel_session(&mut self) {
        self.clear_travel_preparation();
        self.travel_environment_rejections.clear();
    }

    /// Run on canonical scheduler wakes, before any optional recovery guard.
    pub(super) fn prune_travel_preparation(&mut self) {
        if self.pending_travel_preparation.is_some_and(|pending| {
            !self
                .pending_movement
                .as_ref()
                .is_some_and(|movement| pending.matches(self, movement))
        }) {
            self.clear_travel_preparation();
        }
    }

    pub(super) fn travel_preparation_transport_result(&mut self, action: ActionId, accepted: bool) {
        self.prune_travel_preparation();
        if !accepted
            && let Some(pending) = self.pending_travel_preparation.as_mut()
            && pending.action == action
            && Instant::now() < pending.deadline
        {
            pending.rejected = true;
        }
    }

    pub(super) fn observe_travel_preparation(&mut self, observation: &ProtocolObservation) {
        self.prune_travel_preparation();
        let Some(pending) = self.pending_travel_preparation else {
            return;
        };
        let now = Instant::now();
        if now >= pending.deadline || pending.rejected {
            return;
        }
        if let ProtocolObservation::CastFailed {
            spell,
            reason,
            target,
        } = observation
            && *spell == pending.spell
            && target.is_none_or(|target| target == pending.player)
        {
            if *reason == ONLY_OUTDOORS {
                self.remember_travel_rejection(pending.player, *spell, pending.origin, now);
            }
            if let Some(pending) = self.pending_travel_preparation.as_mut() {
                pending.rejected = true;
            }
            self.diagnostic(DiagnosticStream::Transition, "travel_cast_rejected", serde_json::json!({"action_id":pending.action,"movement_id":pending.movement,"spell":spell,"reason":reason}));
        }
        // CastStarted/Finished and an accepted transport receipt are not proof
        // of activation. The next tick checks the player's actual aura/mount.
    }

    fn remember_travel_rejection(
        &mut self,
        player: EntityId,
        spell: u32,
        origin: WorldPosition,
        now: Instant,
    ) {
        self.travel_environment_rejections.retain(|entry| {
            entry.until > now
                && !(entry.player == player
                    && entry.spell == spell
                    && entry.origin.map == origin.map
                    && entry.origin.point.distance(origin.point) <= LOCAL_REJECTION_RADIUS)
        });
        if self.travel_environment_rejections.len() == MAX_LOCAL_REJECTIONS {
            self.travel_environment_rejections.pop_front();
        }
        self.travel_environment_rejections
            .push_back(LocalTravelRejection {
                player,
                spell,
                origin,
                until: now + LOCAL_REJECTION_TTL,
            });
    }

    fn travel_rejected_here(
        &self,
        player: EntityId,
        spell: u32,
        position: WorldPosition,
        now: Instant,
    ) -> bool {
        self.travel_environment_rejections.iter().any(|entry| {
            entry.player == player
                && entry.spell == spell
                && entry.until > now
                && entry.origin.map == position.map
                && entry.origin.point.distance(position.point) <= LOCAL_REJECTION_RADIUS
        })
    }

    fn preparation_context_safe(
        &self,
        movement: &PendingMovement,
        player: WorldPosition,
        locomotion: LocomotionMode,
    ) -> bool {
        let state = &self.state.authoritative;
        let suitable_purpose = matches!(
            movement.purpose,
            MovementPurpose::SearchArea
                | MovementPurpose::EmptyQuestHub
                | MovementPurpose::RepairVendor
                | MovementPurpose::RepairFundingVendor
                | MovementPurpose::GearVendor(_)
                | MovementPurpose::BagVendor(_)
                | MovementPurpose::ClassTrainer
                | MovementPurpose::ClassTrainingVendor
                | MovementPurpose::ProfessionTrainer
                | MovementPurpose::Banker
                | MovementPurpose::Mailbox
        ) || (movement.purpose == MovementPurpose::ApproachGroundedTarget
            && matches!(
                movement.work.key,
                QuestWorkKey::TurnIn { .. } | QuestWorkKey::AcquireQuest { .. }
            )
            && !matches!(
                movement.resume,
                Some(GameplayCommand::Attack(_) | GameplayCommand::Cast { .. })
            ));
        suitable_purpose
            && movement.resume_origin == PlanOrigin::SystemPolicy
            && movement.runtime.epoch == self.state.movement_epoch
            && movement.destination_map_known
            && player.map == movement.destination.map
            && movement.transport.is_none()
            && movement.turn_in_danger.is_none()
            && !movement.awaiting_progress
            && movement.runtime.route.is_none()
            && !self
                .route_job
                .as_ref()
                .is_some_and(|job| !job.task.is_finished())
            && locomotion == LocomotionMode::Ground
            && state.session.in_world
            && !state.desync.suspect
            && self.state.runnable()
            && self.state.activation == ActivationStage::Act
            && !self.world_transfer_held
            && self.debug_hold_remaining_ms(Instant::now()).is_none()
            && self.pending_debug.is_none()
            && state.control.mover.is_none()
            && state.transport.attached != Some(true)
            && state.group.lifecycle == wow_state::group::GroupLifecycle::Solo
            && !matches!(
                self.state.mission.intent,
                MissionIntent::Party { .. }
                    | MissionIntent::Raid { .. }
                    | MissionIntent::Battleground { .. }
                    | MissionIntent::Craft { .. }
                    | MissionIntent::ProfessionLevel { .. }
            )
            && self.state.mission.permissions.contains(PermissionSet::MOVE)
            && self.player_life_status() == PlayerLifeStatus::Alive
            && !state.position.moving
            && !state.inventory.trade.open
            && !self.loot_lifecycle.blocks_open(&state.inventory)
            && self.pending_dismount.is_none()
            && self.pending_facing.is_none()
            && self.active_player_recovery.is_none()
            && self.pending_travel_recovery.is_none()
            && self.authoritative_player_id().is_some_and(|id| {
                state
                    .entities
                    .0
                    .get(&id)
                    .and_then(|entity| entity.in_combat())
                    == Some(false)
            })
            && wow_policy::combat::engagement::attackers(&Snapshot::from_state(state)).is_empty()
    }

    fn travel_action_for(
        &self,
        movement: &PendingMovement,
        position: WorldPosition,
    ) -> Option<TravelAction> {
        self.travel_action_with_surface(movement, position, || {
            self.movement_controller
                .as_ref()
                .and_then(|controller| controller.surface_kind_at(position))
        })
    }

    fn travel_action_with_surface(
        &self,
        movement: &PendingMovement,
        position: WorldPosition,
        observed_surface: impl FnOnce() -> Option<wow_navigation::detour::SurfaceKind>,
    ) -> Option<TravelAction> {
        let state = &self.state.authoritative;
        // A full aura snapshot establishes absence. Previously unseen aura
        // slots are not negative evidence, even for a mount candidate.
        let player_id = self.authoritative_player_id()?;
        if !state.auras.full_snapshot_revision.contains_key(&player_id)
            || !self.observed_travel_forms().is_empty()
            || state
                .active_cast_at(player_id, Millis::wall_clock_now().0)
                .is_some()
        {
            return None;
        }
        let player = state.entities.0.get(&player_id)?;
        if !TRAVEL_FORM_SPELL_IDS
            .iter()
            .any(|spell| state.capabilities.spells.contains(spell))
            && (!self.runtime_tuning.maintenance.auto_mount_enabled
                || !wow_policy::combat::spells::mount_spell_ids()
                    .iter()
                    .any(|spell| state.capabilities.spells.contains(spell)))
        {
            return None;
        }
        let surface = surface_safety(player.movement_flags, observed_surface());
        let snapshot = Snapshot::from_state(state);
        let route_distance_yards = movement.runtime.route.as_ref().map(|route| {
            route
                .points
                .windows(2)
                .map(|pair| pair[0].distance(pair[1]))
                .sum::<f32>()
        });
        let base = TravelContext {
            alive: player.health.map(|(health, _)| health > 0),
            in_combat: player.in_combat(),
            controlled: state.control.mover.is_some(),
            mounted: player.mounted(),
            surface,
            distance_yards: route_distance_yards
                .unwrap_or_else(|| position.point.distance(movement.destination.point)),
            ready_ability: None,
        };
        let now = Instant::now();
        let now_ms = Millis::wall_clock_now().0;
        let mut best_mount = None;
        for (kind, spells) in [
            (
                TravelAbilityKind::SpeedForm,
                TRAVEL_FORM_SPELL_IDS.as_slice(),
            ),
            (
                TravelAbilityKind::Mount,
                wow_policy::combat::spells::mount_spell_ids(),
            ),
        ] {
            if kind == TravelAbilityKind::Mount
                && !self.runtime_tuning.maintenance.auto_mount_enabled
            {
                continue;
            }
            for &spell in spells {
                if movement.travel_preparation_attempts.contains(&Some(spell))
                    || !state.capabilities.spells.contains(&spell)
                    || self.travel_rejected_here(player_id, spell, position, now)
                {
                    continue;
                }
                if let Some(ready) = ready_travel_ability(&snapshot, kind, spell, now_ms) {
                    let mut context = base;
                    context.ready_ability = Some(ready);
                    if let Some(action) = select_travel_action(context, &self.runtime_tuning) {
                        if kind == TravelAbilityKind::SpeedForm {
                            return Some(action);
                        }
                        if let Some(mount) =
                            wow_policy::combat::spells::verified_mount_metadata(spell)
                        {
                            let cast = wow_policy::combat::spells::metadata(spell)
                                .and_then(|data| data.cast_time_ms)
                                .unwrap_or(u32::MAX);
                            let key = (
                                mount.ground_speed_percent,
                                std::cmp::Reverse(cast),
                                std::cmp::Reverse(spell),
                            );
                            if best_mount
                                .as_ref()
                                .is_none_or(|(previous, _)| key > *previous)
                            {
                                best_mount = Some((key, action));
                            }
                        }
                    }
                }
            }
        }
        best_mount.map(|(_, action)| action)
    }

    fn travel_ability_active(&self, kind: TravelAbilityKind, spell: u32) -> bool {
        match kind {
            TravelAbilityKind::SpeedForm => self.observed_travel_forms().contains(&spell),
            TravelAbilityKind::Mount => self.observed_mounted() == Some(true),
        }
    }

    async fn dispatch_travel_preparation(
        &mut self,
        movement: &mut PendingMovement,
        position: WorldPosition,
        action: TravelAction,
    ) -> PreparationDecision {
        let Some(slot) = movement
            .travel_preparation_attempts
            .iter_mut()
            .find(|slot| slot.is_none())
        else {
            return PreparationDecision::Continue;
        };
        *slot = Some(action.spell());
        let Some(player) = self.authoritative_player_id() else {
            return PreparationDecision::Continue;
        };
        // Optional acceleration must never prevent the actor from reading an
        // urgent observation while its bounded outbound channel is full.
        if self.proxy.capacity() == 0 {
            self.diagnostic(
                DiagnosticStream::Transition,
                "travel_preparation_backpressure",
                serde_json::json!({"movement_id":movement.runtime.id,"spell":action.spell()}),
            );
            return PreparationDecision::Continue;
        }
        let action_id = ActionId(self.next_action);
        let stamp = self.state.stamp();
        let running = self
            .propose_command(
                GameplayCommand::Cast {
                    spell: action.spell(),
                    target: None,
                },
                false,
            )
            .await;
        if !running {
            return PreparationDecision::TransportClosed;
        }
        if self.last_dispatch != DispatchOutcome::Sent {
            return PreparationDecision::Continue;
        }
        self.pending_travel_preparation = Some(PendingTravelPreparation {
            movement: movement.runtime.id,
            work: movement.work.id,
            destination: movement.destination,
            stamp,
            player,
            origin: position,
            action: action_id,
            kind: action.kind(),
            spell: action.spell(),
            deadline: Instant::now() + ACTIVATION_TIMEOUT,
            rejected: false,
        });
        self.waiting(format!(
            "travel spell {} is waiting for authoritative activation",
            action.spell()
        ));
        PreparationDecision::Wait
    }

    /// Prepare at the existing owned ground-movement admission, not at each
    /// caller. One cast at a time, at most two distinct abilities per movement.
    pub(super) async fn service_travel_preparation(
        &mut self,
        movement: &mut PendingMovement,
        player: WorldPosition,
        locomotion: LocomotionMode,
    ) -> PreparationDecision {
        if movement.travel_preparation_done {
            return PreparationDecision::Continue;
        }
        if !self.preparation_context_safe(movement, player, locomotion) {
            self.clear_travel_preparation();
            movement.travel_preparation_done = true;
            return PreparationDecision::Continue;
        }
        if let Some(pending) = self.pending_travel_preparation {
            if !pending.matches(self, movement) {
                self.clear_travel_preparation();
                movement.travel_preparation_done = true;
                return PreparationDecision::Continue;
            }
            if self.travel_ability_active(pending.kind, pending.spell) {
                self.clear_travel_preparation();
                movement.travel_preparation_done = true;
                self.diagnostic(DiagnosticStream::Transition, "travel_activation_observed", serde_json::json!({"action_id":pending.action,"movement_id":pending.movement,"spell":pending.spell}));
                return PreparationDecision::Continue;
            }
            if Instant::now() >= pending.deadline {
                self.clear_travel_preparation();
                movement.travel_preparation_done = true;
                self.diagnostic(DiagnosticStream::Transition, "travel_activation_timeout", serde_json::json!({"action_id":pending.action,"movement_id":pending.movement,"spell":pending.spell}));
                return PreparationDecision::Continue;
            }
            if !pending.rejected {
                self.waiting(format!(
                    "travel spell {} is waiting for authoritative activation",
                    pending.spell
                ));
                return PreparationDecision::Wait;
            }
            // A correlated failure can try a different available ability.
            self.clear_travel_preparation();
        }
        if !TRAVEL_FORM_SPELL_IDS
            .iter()
            .any(|spell| self.state.authoritative.capabilities.spells.contains(spell))
            && (!self.runtime_tuning.maintenance.auto_mount_enabled
                || !self
                    .state
                    .authoritative
                    .capabilities
                    .spells
                    .iter()
                    .any(|spell| {
                        wow_policy::combat::spells::verified_mount_metadata(*spell).is_some()
                    }))
        {
            movement.travel_preparation_done = true;
            return PreparationDecision::Continue;
        }
        if !self
            .travel_source_proof
            .as_ref()
            .is_some_and(|proof| proof.current())
        {
            movement.travel_preparation_done = true;
            return PreparationDecision::Continue;
        }
        // A checked local environment result comes from the existing vision
        // request, never from map ID or mere ground support. A short existing
        // first-sample wait is the only added admission wait.
        let context = self.navigation_vision_context(movement, player, locomotion);
        let environment = context.and_then(|context| {
            self.local_vision
                .latest_environment(context, Instant::now())
        });
        if !environment.is_some_and(|evidence| {
            evidence.environment == wow_navigation::environment::LocalEnvironment::Outdoor
        }) {
            if environment.is_none() && self.wait_for_initial_vision_sample(movement, player) {
                return PreparationDecision::Wait;
            }
            self.diagnostic(DiagnosticStream::Transition,"travel_environment_rejected",serde_json::json!({"movement_id":movement.runtime.id,"environment":environment.map(|evidence|evidence.environment).unwrap_or(wow_navigation::environment::LocalEnvironment::Unknown),"source":environment.map(|evidence|evidence.source)}));
            movement.travel_preparation_done = true;
            return PreparationDecision::Continue;
        }
        // Visible dynamic area-supporting models cannot be classified by the
        // static WMO cache. Scope the uncertainty to nearby observed objects.
        if self.state.authoritative.entities.0.values().any(|entity| {
            entity.kind == wow_state::entities::EntityKind::GameObject
                && entity.position.is_some_and(|observed| {
                    observed.map == player.map && observed.point.distance(player.point) <= 3.
                })
        }) {
            movement.travel_preparation_done = true;
            return PreparationDecision::Continue;
        }
        let Some(action) = self.travel_action_for(movement, player) else {
            movement.travel_preparation_done = true;
            return PreparationDecision::Continue;
        };
        let result = self
            .dispatch_travel_preparation(movement, player, action)
            .await;
        if result == PreparationDecision::Continue {
            movement.travel_preparation_done = true;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::test_engine;
    use super::*;

    fn fixture() -> (
        LaneEngine,
        mpsc::Receiver<WorkerToProxy>,
        WorldPosition,
        TravelAction,
    ) {
        let player = EntityId(1);
        let origin = WorldPosition {
            map: 1,
            point: Vec3::default(),
            orientation: 0.,
        };
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.position.player = Some(origin);
        state.position.provenance = MovementProvenance::Server;
        state.capabilities.class_id = Some(11);
        state.capabilities.spells.insert(783);
        state.entities.0.insert(
            player,
            wow_state::entities::EntityState {
                id: player,
                kind: wow_state::entities::EntityKind::Player,
                position: Some(origin),
                health: Some((100, 100)),
                power_type: Some(0),
                power: Some((100, 100)),
                base_health: Some(100),
                base_mana: Some(100),
                power_cost_modifiers: Some([0; 7]),
                power_cost_multipliers: Some([0.; 7]),
                shapeshift_form: Some(0),
                aura_state: Some(0),
                unit_flags: Some(0),
                mount_display_id: Some(0),
                movement_flags: Some(0),
                ..Default::default()
            },
        );
        reduce(
            &mut state,
            ProtocolObservation::AuraSnapshot {
                entity: player,
                auras: vec![],
            },
        );
        let ready = ready_travel_ability(
            &Snapshot::from_state(&state),
            TravelAbilityKind::SpeedForm,
            783,
            u64::MAX,
        )
        .unwrap();
        let action = select_travel_action(
            TravelContext {
                alive: Some(true),
                in_combat: Some(false),
                controlled: false,
                mounted: Some(false),
                surface: wow_policy::travel::SurfaceSafety::Safe,
                distance_yards: 100.,
                ready_ability: Some(ready),
            },
            &Default::default(),
        )
        .unwrap();
        let (mut engine, proxy) = test_engine(Mission::quest(MissionId(1)), state);
        let destination = WorldPosition {
            point: Vec3::new(100., 0., 0.),
            ..origin
        };
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 1,
            objective: 0,
            destination,
        });
        engine.queue_world_movement(
            destination,
            5.,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );
        (engine, proxy, origin, action)
    }

    async fn dispatch(
        engine: &mut LaneEngine,
        origin: WorldPosition,
        action: TravelAction,
    ) -> PreparationDecision {
        let mut movement = engine.pending_movement.take().unwrap();
        let decision = engine
            .dispatch_travel_preparation(&mut movement, origin, action)
            .await;
        engine.pending_movement = Some(movement);
        decision
    }

    async fn service(engine: &mut LaneEngine, origin: WorldPosition) -> PreparationDecision {
        let mut movement = engine.pending_movement.take().unwrap();
        let decision = engine
            .service_travel_preparation(&mut movement, origin, LocomotionMode::Ground)
            .await;
        engine.pending_movement = Some(movement);
        decision
    }

    #[tokio::test]
    async fn travel_dispatch_requires_actual_sent_not_worker_liveness() {
        for mounted in [false, true] {
            let (mut engine, mut proxy, origin, action) = fixture();
            if mounted {
                engine
                    .state
                    .authoritative
                    .entities
                    .0
                    .get_mut(&EntityId(1))
                    .unwrap()
                    .mount_display_id = Some(12);
            } else {
                engine.state.mission.permissions = PermissionSet::MOVE;
            }
            assert_eq!(
                dispatch(&mut engine, origin, action).await,
                PreparationDecision::Continue
            );
            assert!(engine.pending_travel_preparation.is_none());
            assert!(proxy.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn travel_receipt_and_cast_finish_are_not_activation() {
        let (mut engine, mut proxy, origin, action) = fixture();
        assert_eq!(
            dispatch(&mut engine, origin, action).await,
            PreparationDecision::Wait
        );
        let pending = engine.pending_travel_preparation.unwrap();
        assert!(
            matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(sent)) if sent.id() == pending.action && sent.command() == &GameplayCommand::Cast { spell: 783, target: None })
        );
        engine.travel_preparation_transport_result(ActionId(pending.action.0 + 1), false);
        assert!(!engine.pending_travel_preparation.unwrap().rejected);
        engine.travel_preparation_transport_result(pending.action, true);
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::CastFinished {
                        caster: EntityId(1),
                        spell: 783
                    }
                ))
                .await
        );
        assert_eq!(
            service(&mut engine, origin).await,
            PreparationDecision::Wait
        );
        assert!(
            engine
                .handle(LaneMessage::Observation(ProtocolObservation::AuraSlot {
                    entity: EntityId(1),
                    slot: 1,
                    aura: Some(wow_state::auras::AuraInstance {
                        slot: 1,
                        spell: 783,
                        positive: Some(true),
                        caster: Some(EntityId(1)),
                        max_duration_ms: None,
                        remaining_ms: None,
                        observed_at_ms: None
                    })
                }))
                .await
        );
        assert_eq!(
            service(&mut engine, origin).await,
            PreparationDecision::Continue
        );
        assert!(engine.pending_travel_preparation.is_none());
        assert!(
            engine
                .pending_movement
                .as_ref()
                .unwrap()
                .travel_preparation_done
        );
        assert!(proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn travel_timeout_and_transport_rejection_release_owned_route() {
        for transport_rejected in [false, true] {
            let (mut engine, mut proxy, origin, action) = fixture();
            assert_eq!(
                dispatch(&mut engine, origin, action).await,
                PreparationDecision::Wait
            );
            let pending = engine.pending_travel_preparation.unwrap();
            let _ = proxy.try_recv().unwrap();
            if transport_rejected {
                engine.travel_preparation_transport_result(pending.action, false);
            } else {
                engine.pending_travel_preparation.as_mut().unwrap().deadline =
                    Instant::now() - Duration::from_millis(1);
            }
            assert_eq!(
                service(&mut engine, origin).await,
                PreparationDecision::Continue
            );
            assert!(engine.pending_travel_preparation.is_none());
            assert_eq!(
                engine.pending_movement.as_ref().unwrap().runtime.id,
                pending.movement
            );
            assert!(proxy.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn travel_only_outdoors_failure_is_local_spell_specific_and_fenced() {
        let (mut engine, mut proxy, origin, action) = fixture();
        assert_eq!(
            dispatch(&mut engine, origin, action).await,
            PreparationDecision::Wait
        );
        let _ = proxy.try_recv().unwrap();
        let failure = |spell, target| ProtocolObservation::CastFailed {
            spell,
            reason: ONLY_OUTDOORS,
            target,
        };
        engine.observe_travel_preparation(&failure(2645, None));
        engine.observe_travel_preparation(&failure(783, Some(EntityId(99))));
        assert!(!engine.pending_travel_preparation.unwrap().rejected);
        engine.observe_travel_preparation(&failure(783, None));
        assert!(engine.pending_travel_preparation.unwrap().rejected);
        let now = Instant::now();
        assert!(engine.travel_rejected_here(EntityId(1), 783, origin, now));
        assert!(!engine.travel_rejected_here(EntityId(1), 2645, origin, now));
        assert!(!engine.travel_rejected_here(
            EntityId(1),
            783,
            WorldPosition { map: 2, ..origin },
            now
        ));
        assert!(!engine.travel_rejected_here(
            EntityId(1),
            783,
            WorldPosition {
                point: Vec3::new(0., 0., 9.),
                ..origin
            },
            now
        ));
        assert!(!engine.travel_rejected_here(EntityId(1), 783, origin, now + LOCAL_REJECTION_TTL));
        engine.state.ownership = engine.state.ownership.next();
        engine.prune_travel_preparation();
        assert!(engine.pending_travel_preparation.is_none());
        engine.clear_travel_session();
        assert!(engine.travel_environment_rejections.is_empty());
    }

    #[tokio::test]
    async fn travel_preparation_rechecks_strategy_group_control_and_aura_evidence() {
        let (mut engine, _, origin, _) = fixture();
        let mut movement = engine.pending_movement.take().unwrap();
        for purpose in [
            MovementPurpose::SearchArea,
            MovementPurpose::RepairVendor,
            MovementPurpose::ClassTrainer,
            MovementPurpose::Mailbox,
        ] {
            movement.purpose = purpose;
            assert!(engine.preparation_context_safe(&movement, origin, LocomotionMode::Ground));
        }
        movement.purpose = MovementPurpose::ApproachGroundedTarget;
        movement.work.key = QuestWorkKey::TurnIn { quest: 1 };
        assert!(engine.preparation_context_safe(&movement, origin, LocomotionMode::Ground));
        movement.purpose = MovementPurpose::Escape;
        assert!(!engine.preparation_context_safe(&movement, origin, LocomotionMode::Ground));
        movement.purpose = MovementPurpose::SearchArea;
        engine.state.authoritative.group.lifecycle = wow_state::group::GroupLifecycle::Active;
        assert!(!engine.preparation_context_safe(&movement, origin, LocomotionMode::Ground));
        engine.state.authoritative.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
        engine
            .state
            .authoritative
            .auras
            .full_snapshot_revision
            .clear();
        assert!(
            !engine.player_is_on_foot(),
            "empty incomplete aura map is not observed absence"
        );
        assert!(engine.travel_action_for(&movement, origin).is_none());
        engine.state.pause.insert(PauseReasons::PLAYER_CONTROL);
        assert!(!engine.preparation_context_safe(&movement, origin, LocomotionMode::Ground));
    }

    #[test]
    fn known_form_precedes_enabled_mount_and_rejected_form_falls_back() {
        let (mut engine, _, origin, _) = fixture();
        let mut movement = engine.pending_movement.take().unwrap();
        engine.state.authoritative.capabilities.spells.insert(458);
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .level = Some(40);
        engine
            .state
            .authoritative
            .professions
            .skills
            .insert(762, (150, 150));
        let ground = || Some(wow_navigation::detour::SurfaceKind::Ground);
        assert_eq!(
            engine
                .travel_action_with_surface(&movement, origin, ground)
                .unwrap()
                .spell(),
            783
        );
        movement.travel_preparation_attempts[0] = Some(783);
        assert!(
            engine
                .travel_action_with_surface(&movement, origin, ground)
                .is_none(),
            "auto mount default remains disabled"
        );
        engine.runtime_tuning.maintenance.auto_mount_enabled = true;
        assert_eq!(
            engine
                .travel_action_with_surface(&movement, origin, ground)
                .unwrap()
                .spell(),
            458
        );
        engine.state.authoritative.capabilities.spells.insert(23229);
        assert_eq!(
            engine
                .travel_action_with_surface(&movement, origin, ground)
                .unwrap()
                .spell(),
            23229
        );
        engine
            .state
            .authoritative
            .professions
            .skills
            .insert(762, (75, 75));
        assert_eq!(
            engine
                .travel_action_with_surface(&movement, origin, ground)
                .unwrap()
                .spell(),
            458
        );

        assert!(
            engine
                .travel_action_with_surface(&movement, origin, || None)
                .is_none(),
            "unknown ground never authorizes travel cast"
        );
    }

    #[tokio::test]
    async fn new_direct_threat_releases_pending_preparation_and_old_work() {
        let (mut engine, mut proxy, origin, action) = fixture();
        assert_eq!(
            dispatch(&mut engine, origin, action).await,
            PreparationDecision::Wait
        );
        let movement = engine.pending_travel_preparation.unwrap().movement;
        let _ = proxy.try_recv().unwrap();
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::EntityUpsert {
                        entity: wow_state::entities::EntityState {
                            id: EntityId(9),
                            kind: wow_state::entities::EntityKind::Unit,
                            health: Some((100, 100)),
                            unit_flags: Some(0x0008_0000),
                            target: Some(EntityId(1)),
                            hostile: true,
                            position: Some(WorldPosition {
                                point: Vec3::new(3., 0., 0.),
                                ..origin
                            }),
                            ..Default::default()
                        }
                    }
                ))
                .await
        );
        assert!(engine.pending_travel_preparation.is_none());
        assert!(
            !engine
                .pending_movement
                .as_ref()
                .is_some_and(|active| active.runtime.id == movement)
        );
        assert_eq!(engine.state.mission.id, MissionId(1));
    }

    #[tokio::test]
    async fn world_exit_retires_pending_preparation_and_local_rejection_memory() {
        let (mut engine, mut proxy, origin, action) = fixture();
        assert_eq!(
            dispatch(&mut engine, origin, action).await,
            PreparationDecision::Wait
        );
        let _ = proxy.try_recv().unwrap();
        engine.remember_travel_rejection(EntityId(1), 2645, origin, Instant::now());
        assert!(
            engine
                .handle(LaneMessage::Observation(ProtocolObservation::LeftWorld))
                .await
        );
        assert!(engine.pending_travel_preparation.is_none());
        assert!(engine.travel_environment_rejections.is_empty());
    }

    #[tokio::test]
    async fn missing_verified_environment_cannot_start_a_travel_cast() {
        let (mut engine, mut proxy, origin, _) = fixture();
        assert_eq!(
            service(&mut engine, origin).await,
            PreparationDecision::Continue
        );
        assert!(engine.pending_travel_preparation.is_none());
        assert!(
            engine
                .pending_movement
                .as_ref()
                .unwrap()
                .travel_preparation_done
        );
        assert!(proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn travel_preparation_releases_when_player_takes_control() {
        let (mut engine, mut proxy, origin, action) = fixture();
        assert_eq!(
            dispatch(&mut engine, origin, action).await,
            PreparationDecision::Wait
        );
        let _ = proxy.try_recv().unwrap();
        assert!(
            engine
                .handle(LaneMessage::SetPause(PauseReasons::PLAYER_CONTROL))
                .await
        );
        assert!(engine.pending_travel_preparation.is_none());
        assert!(engine.pending_movement.is_none());
        assert!(
            proxy.try_recv().is_err(),
            "do not send a bot stop after manual takeover"
        );
    }

    #[tokio::test]
    async fn full_foreground_queue_cannot_block_manual_control_or_arm_travel_wait() {
        let (mut engine, _proxy, origin, action) = fixture();
        for id in 0..engine.proxy.max_capacity() {
            engine
                .proxy
                .try_send(WorkerToProxy::ReconnectMemoryForgotten(
                    RequestId(id as u64),
                    wow_control_proto::MemoryForgetOutcome::LocalOnlyUnavailable,
                ))
                .unwrap();
        }
        let decision = tokio::time::timeout(
            Duration::from_millis(100),
            dispatch(&mut engine, origin, action),
        )
        .await
        .unwrap();
        assert_eq!(decision, PreparationDecision::Continue);
        assert!(engine.pending_travel_preparation.is_none());
        assert!(
            tokio::time::timeout(
                Duration::from_millis(100),
                engine.propose_command(
                    GameplayCommand::Cast {
                        spell: 783,
                        target: None
                    },
                    false
                )
            )
            .await
            .unwrap()
        );
        assert_eq!(engine.last_dispatch, DispatchOutcome::Rejected);
        assert!(
            tokio::time::timeout(
                Duration::from_millis(100),
                engine.handle(LaneMessage::SetPause(PauseReasons::PLAYER_CONTROL))
            )
            .await
            .unwrap()
        );
        assert!(engine.pending_movement.is_none());
    }

    #[test]
    fn short_installed_route_does_not_trigger_travel_form_for_distant_destination() {
        let (engine, _proxy, origin, _action) = fixture();
        let mut movement = engine.pending_movement.as_ref().unwrap().clone();
        movement.destination.point =
            Vec3::new(origin.point.x + 164.0, origin.point.y, origin.point.z);
        movement.runtime.route = Some(wow_navigation::Route {
            points: vec![
                origin.point,
                Vec3::new(origin.point.x + 0.7, origin.point.y, origin.point.z),
            ],
            cost: 0.7,
        });
        assert!(engine.travel_action_for(&movement, origin).is_none());
    }
}
