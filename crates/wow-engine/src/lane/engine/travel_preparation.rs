//! Task-owned travel ability preparation. Queue acceptance is not activation.
use super::*;
use wow_navigation::LocomotionMode;
use wow_policy::travel::{
    TravelAbilityKind, TravelAction, TravelContext, ready_travel_ability, select_travel_action,
    surface_safety,
};

const LOCAL_REJECTION_RADIUS: f32 = 8.0;
// The WotLK server's SPELL_FAILED_ONLY_OUTDOORS result. The proxy has already
// correlated the cast failure with the bot's spell and cast count.
const ONLY_OUTDOORS: u8 = 93;

/// Exact server extraction used for the dynamic area model classifier.
/// Unknown or changed asset lists never waive the nearby-object guard.
const DYNAMIC_MODEL_FILENAME: &str = "GameObjectModels.dtree";
const DYNAMIC_MODEL_SHA256: &str =
    "4692e30870aeef21eaf74bcbab9ef8258cbc62b559bf4f2aa6eaf8b473d91845";

pub(super) struct TravelDynamicModels {
    proof: wow_infra::world_knowledge::generate::HashedFileEvidence,
    non_wmo: BTreeSet<u32>,
}
impl TravelDynamicModels {
    pub(super) fn verify(controller: &wow_navigation::MovementController) -> Option<Self> {
        let [_, _, root] = controller.static_asset_roots()?;
        let proof = wow_infra::world_knowledge::generate::verify_hashed_files(
            root,
            &BTreeMap::from([(
                DYNAMIC_MODEL_FILENAME.to_owned(),
                DYNAMIC_MODEL_SHA256.to_owned(),
            )]),
        )?;
        let non_wmo =
            parse_non_wmo_models(&std::fs::read(root.join(DYNAMIC_MODEL_FILENAME)).ok()?)?;
        proof.current().then_some(Self { proof, non_wmo })
    }
    fn unrelated_model(&self, entity: &wow_state::entities::EntityState) -> bool {
        self.proof.current() && unrelated_non_wmo(entity, &self.non_wmo)
    }
}
fn unrelated_non_wmo(entity: &wow_state::entities::EntityState, non_wmo: &BTreeSet<u32>) -> bool {
    // Stock transport and map-object transport types are never a mount
    // environment grant. Unknown type/display likewise stays guarded.
    entity.transport_source.is_none()
        && entity
            .game_object_type
            .is_some_and(|kind| !matches!(kind, 11 | 15))
        && entity
            .game_object_display_id
            .is_some_and(|id| non_wmo.contains(&id))
}
fn parse_non_wmo_models(bytes: &[u8]) -> Option<BTreeSet<u32>> {
    let mut rest = bytes.strip_prefix(b"VMAP_4.8")?;
    let mut entries = BTreeMap::new();
    while !rest.is_empty() {
        let id = u32::from_le_bytes(rest.get(..4)?.try_into().ok()?);
        let wmo = *rest.get(4)?;
        let length = u32::from_le_bytes(rest.get(5..9)?.try_into().ok()?) as usize;
        if id == 0 || wmo > 1 || !(1..500).contains(&length) {
            return None;
        }
        let bounds = rest.get(9 + length..9 + length + 24)?;
        if bounds
            .chunks_exact(4)
            .any(|n| !f32::from_le_bytes(n.try_into().unwrap()).is_finite())
        {
            return None;
        }
        if entries.insert(id, wmo).is_some() {
            return None;
        }
        rest = rest.get(9 + length + 24..)?;
    }
    Some(
        entries
            .into_iter()
            .filter_map(|(id, wmo)| (wmo == 0).then_some(id))
            .collect(),
    )
}

#[derive(Clone, Copy, Debug)]
pub(super) struct PendingTravelPreparation {
    movement: MovementId,
    destination: WorldPosition,
    stamp: ValidityStamp,
    player: EntityId,
    origin: WorldPosition,
    action: ActionId,
    kind: TravelAbilityKind,
    spell: u32,
    sent_at: Instant,
    expected_cast_duration: Duration,
    aura_revision: Option<StateRevision>,
    transport_accepted: bool,
}

/// Actual values, not tick counters or the age of an observation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AbilityEvidence {
    known: bool,
    level: Option<u32>,
    riding: Option<u16>,
    power: Option<(u32, u32)>,
    form: Option<u8>,
    mount: Option<u32>,
    cooldown: Option<u64>,
    cooldown_ready: bool,
    in_combat: Option<bool>,
    moving: bool,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct LocalTravelRejection {
    player: EntityId,
    spell: u32,
    origin: WorldPosition,
    // None for ONLY_OUTDOORS: resource or route changes cannot establish
    // that the same spot has become outdoors.
    retry_basis: Option<AbilityEvidence>,
    reason: Option<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PreparationDecision {
    Continue,
    Sent,
    Waiting,
    TransportClosed,
}

impl LaneEngine {
    pub(super) fn clear_travel_session(&mut self) {
        self.pending_travel_preparation = None;
        self.travel_environment_rejections.clear();
    }

    fn travel_ability_evidence(&self, player: EntityId, spell: u32) -> AbilityEvidence {
        let state = &self.state.authoritative;
        let entity = state.entities.0.get(&player);
        AbilityEvidence {
            known: state.capabilities.spells.contains(&spell),
            level: entity.and_then(|entity| entity.level),
            riding: state.professions.skills.get(&762).map(|rank| rank.0),
            power: entity.and_then(|entity| entity.power),
            form: entity.and_then(|entity| entity.shapeshift_form),
            mount: entity.and_then(|entity| entity.mount_display_id),
            cooldown: state.capabilities.spell_cooldowns.get(&spell).copied(),
            cooldown_ready: state
                .capabilities
                .spell_cooldowns
                .get(&spell)
                .is_none_or(|deadline| *deadline <= Millis::wall_clock_now().0),
            in_combat: entity.and_then(|entity| entity.in_combat()),
            moving: state.position.moving,
        }
    }

    /// This lease only prevents conflicting travel casts. Retiring a route,
    /// changing ownership or moving away cannot unwrite a queued cast.
    pub(super) fn travel_preparation_blocks_command(&self, command: &GameplayCommand) -> bool {
        let Some(pending) = self.pending_travel_preparation else {
            return false;
        };
        let spell = match command {
            GameplayCommand::Cast { spell, target }
                if target.is_none_or(|target| target == pending.player) =>
            {
                *spell
            }
            GameplayCommand::MaintainBuff { spell, target } if *target == pending.player => *spell,
            _ => return false,
        };
        spell == pending.spell
            || TRAVEL_FORM_SPELL_IDS.contains(&spell)
            || wow_policy::combat::spells::mount_spell_ids().contains(&spell)
    }

    pub(super) fn prune_travel_preparation(&mut self) {
        let Some(pending) = self.pending_travel_preparation else {
            return;
        };
        if !self.state.authoritative.session.in_world
            || self.authoritative_player_id() != Some(pending.player)
            || self.state.worker != pending.stamp.worker
        {
            self.pending_travel_preparation = None;
            return;
        }
        if self.state.authoritative.session.in_world
            && self.authoritative_player_id() == Some(pending.player)
            && self.state.ownership == pending.stamp.ownership
            && self.state.worker == pending.stamp.worker
            && self
                .state
                .authoritative
                .auras
                .self_cast_auras(pending.player, pending.spell)
                .next()
                .is_some()
            && (pending.kind != TravelAbilityKind::Mount || self.observed_mounted() == Some(true))
        {
            self.pending_travel_preparation = None;
            // An observed state is not a claim that the submitted action caused it.
            self.diagnostic(DiagnosticStream::Transition, "travel_activation_observed", serde_json::json!({"action_id":pending.action,"movement_id":pending.movement,"spell":pending.spell}));
            return;
        }
        // A write or a cast-finished packet is not proof of activation.
        // Retire stale uncertainty after the real verified spell cast time
        // and only when no observed cast still occupies the server actor.
        // This is not a retry interval; identical evidence remains deferred.
        let fresh_aura_absence = self
            .state
            .authoritative
            .auras
            .full_snapshot_revision
            .get(&pending.player)
            .copied()
            .is_some_and(|revision| Some(revision) != pending.aura_revision);
        if (fresh_aura_absence
            || !pending.expected_cast_duration.is_zero()
            || pending.transport_accepted)
            && Instant::now().saturating_duration_since(pending.sent_at)
                >= pending.expected_cast_duration
            && self
                .state
                .authoritative
                .active_cast_at(pending.player, Millis::wall_clock_now().0)
                .is_none()
        {
            self.pending_travel_preparation = None;
            self.remember_travel_rejection(pending, false);
            self.diagnostic(DiagnosticStream::Transition, "travel_activation_unconfirmed", serde_json::json!({"action_id":pending.action,"destination":pending.destination,"spell":pending.spell}));
        }
    }

    pub(super) fn travel_preparation_holds_movement(&self) -> bool {
        let Some(pending) = self.pending_travel_preparation else {
            return false;
        };
        self.state.runnable()
            && self.player_life_status() == PlayerLifeStatus::Alive
            && self
                .state
                .authoritative
                .entities
                .0
                .get(&pending.player)
                .and_then(|player| player.in_combat())
                == Some(false)
            && pending.stamp.ownership == self.state.ownership
            && pending.stamp.worker == self.state.worker
            && self.authoritative_player_id() == Some(pending.player)
            && (!pending.expected_cast_duration.is_zero()
                && Instant::now().saturating_duration_since(pending.sent_at)
                    < pending.expected_cast_duration
                || self
                    .state
                    .authoritative
                    .active_cast_at(pending.player, Millis::wall_clock_now().0)
                    .is_some())
    }

    pub(super) fn travel_preparation_transport_result(&mut self, action: ActionId, accepted: bool) {
        if let Some(pending) = self.pending_travel_preparation.as_mut()
            && pending.action == action
        {
            if accepted {
                if !pending.transport_accepted {
                    pending.sent_at = Instant::now();
                }
                pending.transport_accepted = true;
            } else {
                let pending = self.pending_travel_preparation.take().unwrap();
                self.remember_travel_rejection(pending, false);
            }
        }
    }

    pub(super) fn observe_travel_preparation(&mut self, observation: &ProtocolObservation) {
        let player = self.authoritative_player_id();
        for rejection in &mut self.travel_environment_rejections {
            if player != Some(rejection.player) {
                continue;
            }
            if let Some(evidence) = &mut rejection.retry_basis {
                if let ProtocolObservation::EntityUpsert { entity } = observation
                    && entity.id == rejection.player
                    && rejection.reason == Some(1)
                    && entity.in_combat() == Some(true)
                {
                    evidence.in_combat = Some(true);
                }
                if matches!(
                    observation,
                    ProtocolObservation::PlayerPosition { moving: true, .. }
                ) && rejection.reason == Some(51)
                {
                    evidence.moving = true;
                }
            }
        }
        let Some(pending) = self.pending_travel_preparation else {
            return;
        };
        if let ProtocolObservation::CastFailed {
            spell,
            reason,
            target,
        } = observation
            && *spell == pending.spell
            && target.is_none_or(|target| target == pending.player)
            && self.authoritative_player_id() == Some(pending.player)
            && self.state.worker == pending.stamp.worker
            && self.state.ownership == pending.stamp.ownership
        {
            self.pending_travel_preparation = None;
            self.remember_travel_rejection_reason(pending, Some(*reason));
            self.diagnostic(DiagnosticStream::Transition, "travel_cast_rejected", serde_json::json!({"action_id":pending.action,"movement_id":pending.movement,"spell":spell,"reason":reason}));
        }
    }

    fn remember_travel_rejection(
        &mut self,
        pending: PendingTravelPreparation,
        only_outdoors: bool,
    ) {
        self.remember_travel_rejection_reason(pending, only_outdoors.then_some(ONLY_OUTDOORS));
    }

    fn remember_travel_rejection_reason(
        &mut self,
        pending: PendingTravelPreparation,
        reason: Option<u8>,
    ) {
        // Replace the previous basis for this player's spell, never evict an
        // unchanged blocker because of unrelated spell activity.
        self.travel_environment_rejections
            .retain(|entry| entry.player != pending.player || entry.spell != pending.spell);
        self.travel_environment_rejections
            .push_back(LocalTravelRejection {
                player: pending.player,
                spell: pending.spell,
                origin: pending.origin,
                retry_basis: (reason != Some(ONLY_OUTDOORS))
                    .then_some(self.travel_ability_evidence(pending.player, pending.spell)),
                reason,
            });
    }

    fn travel_rejected_here(
        &self,
        player: EntityId,
        spell: u32,
        position: WorldPosition,
        _destination: WorldPosition,
    ) -> bool {
        self.travel_environment_rejections.iter().any(|entry| {
            entry.player == player
                && entry.spell == spell
                && entry.origin.map == position.map
                && entry.origin.point.distance(position.point) <= LOCAL_REJECTION_RADIUS
                && entry.retry_basis.is_none_or(|evidence| {
                    let current = self.travel_ability_evidence(player, spell);
                    match entry.reason {
                        Some(1) => evidence.in_combat == current.in_combat,
                        Some(51) => evidence.moving == current.moving,
                        Some(67) => {
                            evidence.cooldown == current.cooldown
                                && evidence.cooldown_ready == current.cooldown_ready
                        }
                        Some(85) => evidence.power == current.power,
                        _ => evidence == current,
                    }
                })
        })
    }

    fn travel_attempt_slot(
        &self,
        movement: &PendingMovement,
        player: EntityId,
        spell: u32,
        position: WorldPosition,
    ) -> Option<usize> {
        if self.travel_rejected_here(player, spell, position, movement.destination) {
            return None;
        }
        let slots = &movement.travel_preparation_attempts;
        if let Some(slot) = slots.iter().position(|seen| *seen == Some(spell)) {
            // No second send without a real rejection AND a changed basis.
            // Reuse the initial slot, retaining the two-distinct-spells limit.
            return self
                .travel_environment_rejections
                .iter()
                .any(|entry| entry.player == player && entry.spell == spell)
                .then_some(slot);
        }
        slots.iter().position(Option::is_none)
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
                | MovementPurpose::GroupFollow(_)
                | MovementPurpose::BattlegroundEscort(_)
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
            && state.position.provenance.is_server()
            && state.position.player == Some(player)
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
            && match movement.purpose {
                MovementPurpose::GroupFollow(_) => self.observed_group_mission(),
                MovementPurpose::BattlegroundEscort(_) => {
                    self.battleground_escort_is_current(movement)
                }
                _ => {
                    state.group.lifecycle == wow_state::group::GroupLifecycle::Solo
                        && !matches!(
                            self.state.mission.intent,
                            MissionIntent::Party { .. }
                                | MissionIntent::Raid { .. }
                                | MissionIntent::Battleground { .. }
                                | MissionIntent::Craft { .. }
                                | MissionIntent::ProfessionLevel { .. }
                        )
                }
            }
            && self
                .authoritative_player_id()
                .is_some_and(|id| !state.auras.has_any(id, &[23333, 23335, 34976]))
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
            && wow_policy::combat::engagement::pressure_attackers(&Snapshot::from_state(state))
                .is_empty()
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
        let route_distance_yards = if let Some(route) = movement.runtime.route.as_ref() {
            let route_length = route
                .points
                .windows(2)
                .map(|pair| pair[0].distance(pair[1]))
                .sum::<f32>();
            if let Some(evidence) = movement
                .installed_route_evidence
                .filter(|e| e.matches(&self.state))
                && let Some(controller) = self.movement_controller.as_ref()
            {
                let target = movement.route_target();
                if let Some(remaining) = controller
                    .remaining_route_estimate(position, target)
                    .filter(|remaining| remaining.route_revision == evidence.revision)
                {
                    Some(remaining.remaining_path_estimate.three_d_yards)
                } else if let Some(arc) =
                    controller.route_arc_position(position, target, evidence.revision)
                {
                    Some((route_length - arc.arc_from_plan_start_three_d_yards).max(0.))
                } else if route.points.first().copied() == Some(position.point) {
                    Some(route_length)
                } else {
                    return None; // no exact remaining-path estimate at this pose
                }
            } else if route.points.first().copied() == Some(position.point) {
                Some(route_length)
            } else {
                return None;
            }
        } else {
            None
        };
        let base = TravelContext {
            alive: player.health.map(|(health, _)| health > 0),
            in_combat: player.in_combat(),
            controlled: state.control.mover.is_some(),
            mounted: match player.mounted() {
                Some(true) => Some(false),
                other => other,
            },
            surface,
            distance_yards: route_distance_yards
                .unwrap_or_else(|| position.point.distance(movement.destination.point)),
            ready_ability: None,
        };
        let now_ms = Millis::wall_clock_now().0;
        let observed_speed = state
            .position
            .run_speed_yards_per_second
            .filter(|speed| speed.is_finite() && *speed > 0.);
        let active_form = self.observed_travel_forms();
        let active_bonus = if player.mounted() == Some(true) {
            state.auras.spells(player_id).into_iter().find_map(|spell| {
                wow_policy::travel::travel_speed_bonus_percent(TravelAbilityKind::Mount, spell)
            })
        } else if let [spell] = active_form.as_slice() {
            wow_policy::travel::travel_speed_bonus_percent(TravelAbilityKind::SpeedForm, *spell)
        } else {
            None
        };
        let active = player.mounted() == Some(true) || !active_form.is_empty();
        // Without a matching active ability and observed speed, ordinary
        // continued travel is safer than an unproved upgrade.
        if active && (active_bonus.is_none() || observed_speed.is_none()) {
            return None;
        }
        // WotLK BASE_RUN_SPEED is 7 yd/s; use authoritative current speed
        // when available and infer base only from the verified active bonus.
        let base_speed = observed_speed.unwrap_or(BASE_RUN_SPEED_YARDS_PER_SECOND)
            / (1. + active_bonus.unwrap_or(0) as f32 / 100.);
        let current_eta = base.distance_yards / observed_speed.unwrap_or(base_speed);
        let mut best: Option<(f32, TravelAction)> = None;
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
                if !state.capabilities.spells.contains(&spell)
                    || self
                        .travel_attempt_slot(movement, player_id, spell, position)
                        .is_none()
                {
                    continue;
                }
                if let Some(ready) = ready_travel_ability(&snapshot, kind, spell, now_ms) {
                    let mut context = base;
                    context.ready_ability = Some(ready);
                    if let Some(action) = select_travel_action(context, &self.runtime_tuning)
                        && let Some(eta) = wow_policy::travel::travel_eta_seconds(
                            kind,
                            spell,
                            base.distance_yards,
                            base_speed,
                        )
                        && eta < current_eta
                        && best.as_ref().is_none_or(|(prior, _)| eta < *prior)
                    {
                        best = Some((eta, action));
                    }
                }
            }
        }
        best.map(|(_, action)| action)
    }

    async fn dispatch_travel_preparation(
        &mut self,
        movement: &mut PendingMovement,
        position: WorldPosition,
        action: TravelAction,
    ) -> PreparationDecision {
        if self.pending_travel_preparation.is_some() {
            return PreparationDecision::Continue;
        }
        let Some(player) = self.authoritative_player_id() else {
            return PreparationDecision::Continue;
        };
        let Some(slot) = self.travel_attempt_slot(movement, player, action.spell(), position)
        else {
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
        movement.travel_preparation_attempts[slot] = Some(action.spell());
        self.pending_travel_preparation = Some(PendingTravelPreparation {
            movement: movement.runtime.id,
            destination: movement.destination,
            stamp,
            player,
            origin: position,
            action: action_id,
            kind: action.kind(),
            spell: action.spell(),
            sent_at: Instant::now(),
            expected_cast_duration: Duration::from_millis(u64::from(
                wow_policy::combat::spells::metadata(action.spell())
                    .and_then(|metadata| metadata.cast_time_ms)
                    .unwrap_or(0),
            )),
            aura_revision: self
                .state
                .authoritative
                .auras
                .full_snapshot_revision
                .get(&player)
                .copied(),
            transport_accepted: false,
        });
        PreparationDecision::Sent
    }

    /// Prepare at the existing owned ground-movement admission, not at each
    /// caller. One cast at a time, at most two distinct abilities per movement.
    pub(super) async fn service_travel_preparation(
        &mut self,
        movement: &mut PendingMovement,
        player: WorldPosition,
        locomotion: LocomotionMode,
    ) -> PreparationDecision {
        self.prune_travel_preparation();
        if self.travel_preparation_holds_movement() && !movement.purpose.recovery() {
            return PreparationDecision::Waiting; // retain owned route while real cast can complete
        }
        if self.pending_travel_preparation.is_some()
            || !self.preparation_context_safe(movement, player, locomotion)
        {
            return PreparationDecision::Continue;
        }
        if self.observed_mounted() == Some(true) || !self.observed_travel_forms().is_empty() {
            movement.travel_preparation_done = true;
            if let Some(owner) = self.authoritative_player_id() {
                let state = &self.state.authoritative;
                let mounted = self.observed_mounted() == Some(true);
                self.travel_environment_rejections.retain(|rejection| {
                    rejection.player != owner
                        || state
                            .auras
                            .self_cast_auras(owner, rejection.spell)
                            .next()
                            .is_none()
                        || (!TRAVEL_FORM_SPELL_IDS.contains(&rejection.spell) && !mounted)
                });
            }
        } else if movement.travel_preparation_done && self.player_is_on_foot() {
            // Previously confirmed activation disappeared; this is new
            // authoritative evidence, not an elapsed retry allowance.
            movement.travel_preparation_done = false;
            movement.travel_preparation_attempts = [None; 2];
        }
        if !movement.installed_route_evidence.is_some_and(|evidence| {
            evidence.matches(&self.state)
                && self
                    .movement_controller
                    .as_ref()
                    .and_then(|controller| controller.installed_route_revision())
                    == Some(evidence.revision)
        }) {
            return PreparationDecision::Continue;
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
            return PreparationDecision::Continue;
        }
        if !self
            .travel_source_proof
            .as_ref()
            .is_some_and(|proof| proof.current())
        {
            return PreparationDecision::Continue;
        }
        // A checked local environment result comes from the existing vision
        // request, never from map ID or mere ground support. Missing evidence
        // defers the optional cast, not the route.
        let context = self.navigation_vision_context(movement, player, locomotion);
        let environment = context.and_then(|context| {
            self.local_vision
                .latest_environment(context, Instant::now())
        });
        if !environment.is_some_and(|evidence| {
            evidence.environment == wow_navigation::environment::LocalEnvironment::Outdoor
        }) {
            if context.is_some_and(|context| {
                self.local_vision
                    .initial_sample_pending(context, Instant::now())
            }) {
                return PreparationDecision::Waiting;
            }
            return PreparationDecision::Continue;
        }
        // Visible dynamic area-supporting models cannot be classified by the
        // static WMO cache. Scope the uncertainty to nearby observed objects.
        if self.state.authoritative.entities.0.values().any(|entity| {
            entity.kind == wow_state::entities::EntityKind::GameObject
                && entity.position.is_some_and(|observed| {
                    observed.map == player.map && observed.point.distance(player.point) <= 3.
                })
                && !self
                    .travel_dynamic_models
                    .as_ref()
                    .is_some_and(|models| models.unrelated_model(entity))
        }) {
            return PreparationDecision::Continue;
        }
        let Some(action) = self.travel_action_for(movement, player) else {
            return PreparationDecision::Continue;
        };
        if self.travel_cleanup_required() {
            if self.admit_travel_cleanup(None) {
                return PreparationDecision::Waiting;
            }
            return PreparationDecision::Continue;
        }
        self.dispatch_travel_preparation(movement, player, action)
            .await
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

    #[test]
    fn dynamic_area_guard_requires_known_non_wmo_display_and_nontransport_type() {
        let mut data = b"VMAP_4.8".to_vec();
        for (id, wmo, name) in [
            (7610_u32, 0, b"Hu_Mailbox.m2".as_slice()),
            (9000, 1, b"Building.wmo".as_slice()),
        ] {
            data.extend(id.to_le_bytes());
            data.push(wmo);
            data.extend((name.len() as u32).to_le_bytes());
            data.extend(name);
            data.extend([0; 24]);
        }
        let models = parse_non_wmo_models(&data).unwrap();
        assert_eq!(models, BTreeSet::from([7610]));
        let mut object = wow_state::entities::EntityState {
            game_object_display_id: Some(7610),
            game_object_type: Some(19),
            ..Default::default()
        };
        assert!(unrelated_non_wmo(&object, &models));
        object.game_object_type = Some(11);
        assert!(!unrelated_non_wmo(&object, &models));
        object.game_object_type = Some(15);
        assert!(!unrelated_non_wmo(&object, &models));
        object.game_object_type = Some(19);
        object.game_object_display_id = Some(9000);
        assert!(!unrelated_non_wmo(&object, &models));
        object.game_object_display_id = None;
        assert!(!unrelated_non_wmo(&object, &models));
        assert!(parse_non_wmo_models(&data[..data.len() - 1]).is_none());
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
            PreparationDecision::Sent
        );
        let pending = engine.pending_travel_preparation.unwrap();
        assert!(
            matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(sent)) if sent.id() == pending.action && sent.command() == &GameplayCommand::Cast { spell: 783, target: None })
        );
        engine.travel_preparation_transport_result(ActionId(pending.action.0 + 1), false);
        assert!(engine.pending_travel_preparation.is_some());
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
            PreparationDecision::Continue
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
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::AuraSnapshot {
                        entity: EntityId(1),
                        auras: vec![]
                    }
                ))
                .await
        );
        assert_eq!(
            service(&mut engine, origin).await,
            PreparationDecision::Continue
        );
        let movement = engine.pending_movement.as_ref().unwrap();
        assert!(!movement.travel_preparation_done);
        assert_eq!(
            movement.travel_preparation_attempts, [None; 2],
            "new authoritative aura absence permits reconsideration"
        );
    }

    #[tokio::test]
    async fn unresolved_mount_uses_verified_cast_duration_and_retires_without_retry() {
        let (mut engine, mut proxy, origin, _) = fixture();
        engine.runtime_tuning.maintenance.auto_mount_enabled = true;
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
        let mut movement = engine.pending_movement.take().unwrap();
        movement.destination.point.x = 200.;
        let action = engine
            .travel_action_with_surface(&movement, origin, || {
                Some(wow_navigation::detour::SurfaceKind::Ground)
            })
            .unwrap();
        assert_eq!(action.spell(), 458);
        engine.pending_movement = Some(movement);
        assert_eq!(
            dispatch(&mut engine, origin, action).await,
            PreparationDecision::Sent
        );
        let _ = proxy.try_recv().unwrap();
        let pending = engine.pending_travel_preparation.unwrap();
        assert!(!pending.expected_cast_duration.is_zero());
        assert!(engine.travel_preparation_holds_movement());
        assert_eq!(
            service(&mut engine, origin).await,
            PreparationDecision::Waiting
        );
        assert!(proxy.try_recv().is_err());
        engine.state.pause.insert(PauseReasons::PLAYER_CONTROL);
        assert!(!engine.travel_preparation_holds_movement());
        engine.state.pause.remove(PauseReasons::PLAYER_CONTROL);
        assert!(engine.travel_preparation_holds_movement());
        engine.pending_travel_preparation.as_mut().unwrap().sent_at =
            Instant::now() - pending.expected_cast_duration;
        engine.prune_travel_preparation();
        assert!(!engine.travel_preparation_holds_movement());
        assert!(engine.pending_travel_preparation.is_none());
        assert!(engine.travel_rejected_here(
            pending.player,
            pending.spell,
            origin,
            pending.destination
        ));
    }

    #[tokio::test]
    async fn unresolved_travel_cast_yields_route_but_retains_physical_fence() {
        let (mut engine, mut proxy, origin, action) = fixture();
        assert_eq!(
            dispatch(&mut engine, origin, action).await,
            PreparationDecision::Sent
        );
        let pending = engine.pending_travel_preparation.unwrap();
        let _ = proxy.try_recv().unwrap();
        for _ in 0..3 {
            assert_eq!(
                service(&mut engine, origin).await,
                PreparationDecision::Continue
            );
            assert_eq!(
                dispatch(&mut engine, origin, action).await,
                PreparationDecision::Continue
            );
        }
        assert!(
            engine.travel_preparation_blocks_command(&GameplayCommand::Cast {
                spell: 783,
                target: None
            })
        );
        assert!(!engine.travel_preparation_blocks_command(&GameplayCommand::MoveTo(origin.point)));
        engine.state.ownership = engine.state.ownership.next();
        engine.prune_travel_preparation();
        assert_eq!(
            engine.pending_travel_preparation.unwrap().action,
            pending.action
        );
        engine.travel_preparation_transport_result(ActionId(pending.action.0 + 1), false);
        assert!(engine.pending_travel_preparation.is_some());
        engine.travel_preparation_transport_result(pending.action, false);
        assert!(engine.pending_travel_preparation.is_none());
        assert!(engine.travel_rejected_here(
            pending.player,
            pending.spell,
            origin,
            pending.destination
        ));
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&pending.player)
            .unwrap()
            .power = Some((90, 100));
        assert!(!engine.travel_rejected_here(
            pending.player,
            pending.spell,
            origin,
            pending.destination
        ));
        assert_eq!(
            engine.travel_attempt_slot(
                engine.pending_movement.as_ref().unwrap(),
                pending.player,
                pending.spell,
                origin
            ),
            Some(0),
            "matching rejection and changed ability evidence reopen the same route slot"
        );
        assert!(proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn rejection_reopens_only_on_relevant_evidence_not_changed_destination() {
        let (mut engine, mut proxy, origin, action) = fixture();
        assert_eq!(
            dispatch(&mut engine, origin, action).await,
            PreparationDecision::Sent
        );
        let pending = engine.pending_travel_preparation.unwrap();
        let _ = proxy.try_recv().unwrap();
        assert!(
            engine
                .handle(LaneMessage::DebugTransportResult {
                    action: pending.action,
                    accepted: true
                })
                .await
        );
        assert!(
            engine
                .handle(LaneMessage::Observation(ProtocolObservation::CastFailed {
                    spell: pending.spell,
                    reason: 1, // affecting combat
                    target: Some(pending.player),
                }))
                .await
        );
        let destination = WorldPosition {
            point: Vec3::new(200., 0., 0.),
            ..origin
        };
        assert!(engine.travel_rejected_here(pending.player, pending.spell, origin, destination));
        let mut enemy_evidence = engine.state.authoritative.entities.0[&pending.player].clone();
        enemy_evidence.unit_flags = Some(0x0008_0000);
        engine.observe_travel_preparation(&ProtocolObservation::EntityUpsert {
            entity: enemy_evidence.clone(),
        });
        engine
            .state
            .authoritative
            .entities
            .0
            .insert(pending.player, enemy_evidence.clone());
        assert!(engine.travel_rejected_here(pending.player, pending.spell, origin, destination));
        enemy_evidence.unit_flags = Some(0);
        engine.observe_travel_preparation(&ProtocolObservation::EntityUpsert {
            entity: enemy_evidence.clone(),
        });
        engine
            .state
            .authoritative
            .entities
            .0
            .insert(pending.player, enemy_evidence);
        assert!(!engine.travel_rejected_here(pending.player, pending.spell, origin, destination));
        assert_eq!(
            engine.travel_attempt_slot(
                engine.pending_movement.as_ref().unwrap(),
                pending.player,
                pending.spell,
                origin
            ),
            Some(0)
        );
        // Independent transport rejection uses actual first dispatch.
        let (mut engine, mut proxy, origin, action) = fixture();
        assert_eq!(
            dispatch(&mut engine, origin, action).await,
            PreparationDecision::Sent
        );
        let receipt = engine.pending_travel_preparation.unwrap();
        let _ = proxy.try_recv().unwrap();
        engine.travel_preparation_transport_result(receipt.action, false);
        assert!(engine.pending_travel_preparation.is_none());
        assert!(engine.travel_rejected_here(receipt.player, receipt.spell, origin, destination));
        assert_eq!(
            dispatch(&mut engine, origin, action).await,
            PreparationDecision::Continue
        );
        assert!(proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn travel_only_outdoors_failure_is_local_spell_specific_and_fenced() {
        let (mut engine, mut proxy, origin, action) = fixture();
        assert_eq!(
            dispatch(&mut engine, origin, action).await,
            PreparationDecision::Sent
        );
        let _ = proxy.try_recv().unwrap();
        let failure = |spell, target| ProtocolObservation::CastFailed {
            spell,
            reason: ONLY_OUTDOORS,
            target,
        };
        engine.observe_travel_preparation(&failure(2645, None));
        engine.observe_travel_preparation(&failure(783, Some(EntityId(99))));
        assert!(engine.pending_travel_preparation.is_some());
        engine.observe_travel_preparation(&failure(783, None));
        assert!(engine.pending_travel_preparation.is_none());
        let destination = engine.pending_movement.as_ref().unwrap().destination;
        assert!(engine.travel_rejected_here(EntityId(1), 783, origin, destination));
        assert!(!engine.travel_rejected_here(EntityId(1), 2645, origin, destination));
        assert!(!engine.travel_rejected_here(
            EntityId(1),
            783,
            WorldPosition { map: 2, ..origin },
            destination
        ));
        assert!(!engine.travel_rejected_here(
            EntityId(1),
            783,
            WorldPosition {
                point: Vec3::new(0., 0., 9.),
                ..origin
            },
            destination
        ));
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .power = Some((50, 100));
        assert!(engine.travel_rejected_here(EntityId(1), 783, origin, destination));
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
    fn fastest_ready_travel_ability_changes_with_verified_distance_and_skill() {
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
        engine.runtime_tuning.maintenance.auto_mount_enabled = false;
        assert_eq!(
            engine
                .travel_action_with_surface(&movement, origin, ground)
                .unwrap()
                .spell(),
            783
        );
        engine.runtime_tuning.maintenance.auto_mount_enabled = true;
        movement.destination.point.x = 200.;
        assert_eq!(
            engine
                .travel_action_with_surface(&movement, origin, ground)
                .unwrap()
                .spell(),
            458
        );
        engine.runtime_tuning.maintenance.auto_mount_enabled = false;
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
            23229,
            "verified known direct mount is not subject to acquisition rank"
        );

        assert!(
            engine
                .travel_action_with_surface(&movement, origin, || None)
                .is_none(),
            "unknown ground never authorizes travel cast"
        );
    }

    #[tokio::test]
    async fn new_direct_threat_releases_old_work_not_the_physical_cast() {
        let (mut engine, mut proxy, origin, action) = fixture();
        assert_eq!(
            dispatch(&mut engine, origin, action).await,
            PreparationDecision::Sent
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
        assert!(engine.pending_travel_preparation.is_some());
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
            PreparationDecision::Sent
        );
        let _ = proxy.try_recv().unwrap();
        engine.remember_travel_rejection(engine.pending_travel_preparation.unwrap(), true);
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
            !engine
                .pending_movement
                .as_ref()
                .unwrap()
                .travel_preparation_done
        );
        assert!(proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn manual_control_retires_route_not_an_unresolved_cast() {
        let (mut engine, mut proxy, origin, action) = fixture();
        assert_eq!(
            dispatch(&mut engine, origin, action).await,
            PreparationDecision::Sent
        );
        let _ = proxy.try_recv().unwrap();
        assert!(
            engine
                .handle(LaneMessage::SetPause(PauseReasons::PLAYER_CONTROL))
                .await
        );
        assert!(engine.pending_travel_preparation.is_some());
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
        // Each operation must complete on the first poll, not merely before
        // an arbitrary test deadline.
        fn immediately<F: std::future::Future>(future: F) -> F::Output {
            use std::task::{Context, Poll, Waker};
            let mut context = Context::from_waker(Waker::noop());
            match std::pin::pin!(future).poll(&mut context) {
                Poll::Ready(result) => result,
                Poll::Pending => panic!("full foreground queue blocked a lane operation"),
            }
        }
        let decision = immediately(dispatch(&mut engine, origin, action));
        assert_eq!(decision, PreparationDecision::Continue);
        assert!(engine.pending_travel_preparation.is_none());
        assert!(immediately(engine.propose_command(
            GameplayCommand::Cast {
                spell: 783,
                target: None
            },
            false
        )));
        assert_eq!(engine.last_dispatch, DispatchOutcome::Rejected);
        assert!(immediately(
            engine.handle(LaneMessage::SetPause(PauseReasons::PLAYER_CONTROL))
        ));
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
