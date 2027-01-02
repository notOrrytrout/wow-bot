use super::*;
use serde_json::{Value, json};
use wow_policy::combat::survival::{Encounter, assess, escape_route_is_safe, ring};
use wow_policy::risk::ground_effects::{
    GroundEffectRisk, GroundEffectSource, GroundEffects, observed_hostile_ground_effects,
};
use wow_state::environmental_damage::{EnvironmentalDamage, EnvironmentalDamageKind};

// The policy generates at most three 16-direction rings per attempt.
const MAX_ESCAPE_FAILURES: usize = 48;
const ESCAPE_FAILURE_RADIUS: f32 = 4.;
// The reclaim policy proposes one 16-direction ring and its center.
const MAX_CORPSE_APPROACH_FAILURES: usize = 17;
// An approach is bounded by exact attempted origins and progress. This
// separate small history closes repeat/oscillation without charging another
// death route admission. The controlled static replay uses this same cap.
const MAX_STATIC_ROUTE_JOINS: usize = 24;

#[derive(Clone, Copy, Debug, PartialEq)]
enum StaticJoinOwner {
    Corpse {
        death_generation: u64,
        corpse: WorldPosition,
    },
    PlannedQuest {
        key: SearchKey,
        work_hint: Option<WorldPosition>,
        objective: StaticQuestObjective,
    },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StaticQuestObjective {
    Target {
        kind: wow_state::quests::QuestTargetKind,
        entry: u32,
        required: u32,
        item_drop: u32,
        credit: u32,
    },
    Item {
        required: u32,
        credit: u32,
    },
}
impl StaticJoinOwner {
    fn is_quest(self) -> bool {
        matches!(self, Self::PlannedQuest { .. })
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct StaticJoinScope {
    context: wow_navigation::GroundPreviewContext,
    movement: MovementId,
    work: QuestWorkId,
    owner: StaticJoinOwner,
    destination: WorldPosition,
    route_target: Vec3,
    acceptable_range: f32,
    route_revision: u64,
    stop_client_time: u32,
    stop_state: StateRevision,
}
#[derive(Clone, Debug)]
struct StaticJoinProgress {
    scope: StaticJoinScope,
    // Independent of the ordinary cursor/watchdog tracker, which may
    // already have consumed an operational prediction of this same step.
    arc_progress: MovementArcProgress,
    forward_observed: bool,
    sent: Option<(ShortRecoveryDispatch, u32)>,
}
#[derive(Clone, Debug, Default)]
pub(super) struct StaticRouteJoin {
    pub(super) pending: Option<StaticJoinScope>,
    stop_confirmed: bool,
    origins: Vec<WorldPosition>,
    progress: Option<StaticJoinProgress>,
}
impl StaticRouteJoin {
    pub(super) fn allows_another(&self, origin: WorldPosition, revision: u64) -> bool {
        self.origins.len() < MAX_STATIC_ROUTE_JOINS
            && !self
                .origins
                .iter()
                .any(|old| old.map == origin.map && old.point.distance(origin.point) < 0.35)
            && self.progress.as_ref().is_none_or(|progress| {
                progress.scope.route_revision == revision && progress.forward_observed
            })
    }
    /// Only the exact physical settlement admits the semantic join.
    pub(super) fn note_stop_settled(&mut self, stop: &PendingOwnedStop) -> bool {
        let matches = self.pending.is_some_and(|scope| {
            scope.stop_client_time == stop.handoff.client_time
                && scope.stop_state == stop.handoff.stamp.state
                && scope.context.character == stop.handoff.character.unwrap_or(0)
                && scope.destination.map == stop.handoff.map.unwrap_or(u32::MAX)
                && ValidityStamp {
                    state: stop.handoff.stamp.state,
                    ..scope.context.stamp
                } == stop.handoff.stamp
        });
        if matches {
            self.stop_confirmed = true;
        }
        matches
    }
    pub(super) fn needs_progress(&self) -> bool {
        self.progress
            .as_ref()
            .is_some_and(|progress| !progress.forward_observed)
    }
    pub(super) fn transport_result(&mut self, action: ActionId, accepted: bool) {
        if let Some((sent, _)) = self
            .progress
            .as_mut()
            .and_then(|progress| progress.sent.as_mut())
        {
            sent.transport_result(action, accepted);
        }
    }
}
pub(super) struct StaticJoinJob {
    pub(super) task: JoinHandle<
        Result<Option<wow_navigation::CheckedGroundStaticJoin>, wow_navigation::NavigationError>,
    >,
    scope: StaticJoinScope,
    request: wow_navigation::GroundStaticJoinRequest,
    evidence: wow_navigation::GroundStaticJoinEvidence,
    failure: wow_navigation::GroundRoutePreviewFailure,
}

impl PendingMovement {
    pub(super) fn record_static_join_step(
        &mut self,
        controller: &wow_navigation::MovementController,
        from: WorldPosition,
        client_time: u32,
        sent: ShortRecoveryDispatch,
    ) {
        let Some(progress) = self
            .static_route_join
            .progress
            .as_mut()
            .filter(|p| !p.forward_observed)
        else {
            return;
        };
        let Some(arc) = controller.route_arc_position(
            from,
            progress.scope.route_target,
            progress.scope.route_revision,
        ) else {
            progress.sent = None;
            return;
        };
        // A corrected origin is a new baseline only. It cannot count as
        // actual forward travel; a genuinely observed sent step must follow.
        progress
            .arc_progress
            .observe(arc, self.progress_provenance, false);
        progress.sent = Some((sent, client_time));
    }

    pub(super) fn observe_static_join_progress(
        &mut self,
        state: &LaneState,
        controller: &wow_navigation::MovementController,
        position: WorldPosition,
        client_time: Option<u32>,
        revision: StateRevision,
        corrected: bool,
    ) {
        let Some(progress) = self
            .static_route_join
            .progress
            .as_mut()
            .filter(|p| !p.forward_observed)
        else {
            return;
        };
        let Some((sent, baseline_time)) = progress.sent else {
            return;
        };
        if !sent.authority_matches(
            state.stamp(),
            state.authoritative.session.character_guid.map(EntityId),
        ) || sent.transport == Some(false)
            || revision <= sent.stamp.state
            || !client_time.is_some_and(|time| player_client_time_is_newer(time, baseline_time))
            || state.authoritative.position.provenance != MovementProvenance::Server
            || position.map != self.destination.map
            || !self
                .installed_route_evidence
                .is_some_and(|e| e.revision == progress.scope.route_revision && e.matches(state))
        {
            return;
        }
        if corrected || position.point != sent.requested {
            // A conflicting authoritative pose cannot later be promoted
            // into forward proof for this old action. A new checked Sent
            // step may establish its own conservative baseline.
            progress.sent = None;
            return;
        }
        let Some(arc) = controller.route_arc_position(
            position,
            progress.scope.route_target,
            progress.scope.route_revision,
        ) else {
            return;
        };
        progress.forward_observed =
            progress
                .arc_progress
                .observe(arc, MovementProvenance::Server, true);
        progress.sent = None;
    }
}

impl LaneEngine {
    fn planned_quest_static_join_owner(
        &self,
        movement: &PendingMovement,
        locomotion: wow_navigation::LocomotionMode,
    ) -> Option<(wow_navigation::GroundPreviewContext, StaticJoinOwner)> {
        let state = &self.state.authoritative;
        let player = self.active_mover_position()?;
        let SearchDetour::Planned(target) = movement.search_detour else {
            return None;
        };
        let context = self.ordinary_ground_prefix_context(movement, locomotion)?;
        if movement.purpose != MovementPurpose::SearchArea
            || !matches!(self.state.mission.intent, MissionIntent::Quest)
            || !self
                .state
                .mission
                .permissions
                .contains(PermissionSet::QUEST | PermissionSet::MOVE)
            || self.player_life_status() != PlayerLifeStatus::Alive
            || !state.session.in_world
            || state.transport.attached != Some(false)
            || !matches!(
                state.position.provenance,
                MovementProvenance::Server | MovementProvenance::BotPrediction
            )
            || locomotion.blocks_ground_steps(self.active_movement_flags())
            || self.lane_ground_airborne()
            || movement.airborne_hold.is_some()
            || movement.abbey_ingress.is_some()
            || movement.resume.is_some()
            || movement.resume_pending.is_some()
            || !movement.destination_map_known
            || player.map != movement.destination.map
            || movement.runtime.destination != movement.destination
            || movement.requested_goal.map != Some(movement.destination.map)
            || movement.requested_goal.point != movement.destination.point
            || movement.requested_goal.acceptable_range != QUEST_SEARCH_ARRIVAL_RANGE
            || movement.acceptable_range != QUEST_SEARCH_ARRIVAL_RANGE
            || !target.is_finite()
            || target == movement.destination.point
            || target.distance(movement.destination.point)
                > QUEST_SEARCH_ARRIVAL_RANGE - DETOUR_RANGE
            || !self
                .current_work
                .as_ref()
                .is_some_and(|work| work.id == movement.work.id && work.key == movement.work.key)
            || !state.quests.journal_authoritative
        {
            return None;
        }
        let key = quest_search_key(&movement.work.key)?;
        let progress = state.quests.active.get(&key.0)?;
        let definition = state.quests.definitions.get(&key.0)?;
        if progress.complete || definition.quest != key.0 {
            return None;
        }
        let (work_hint, objective) = match &movement.work.key {
            QuestWorkKey::TravelToObjective {
                objective,
                destination,
                ..
            } => {
                let target = definition.targets.iter().find(|t| t.slot == *objective)?;
                let credit = *progress.objectives.get(*objective)?;
                if target.entry == 0 || credit >= target.required {
                    return None;
                }
                (
                    Some(*destination),
                    StaticQuestObjective::Target {
                        kind: target.kind,
                        entry: target.entry,
                        required: target.required,
                        item_drop: target.item_drop,
                        credit,
                    },
                )
            }
            QuestWorkKey::CollectItem { item, .. } => {
                if !self.quest_item_collection_allowed() {
                    return None;
                }
                let required = definition
                    .items
                    .iter()
                    .filter(|i| i.item == *item)
                    .map(|i| i.required)
                    .max()?;
                let credit = state.inventory.carried_count(*item)?;
                if credit >= required {
                    return None;
                }
                (None, StaticQuestObjective::Item { required, credit })
            }
            _ => return None,
        };
        Some((
            context,
            StaticJoinOwner::PlannedQuest {
                key,
                work_hint,
                objective,
            },
        ))
    }

    fn static_join_owner(
        &self,
        movement: &PendingMovement,
        locomotion: wow_navigation::LocomotionMode,
    ) -> Option<(wow_navigation::GroundPreviewContext, StaticJoinOwner)> {
        if let Some(context) = self.corpse_ground_prefix_context(movement, locomotion) {
            return Some((
                context,
                StaticJoinOwner::Corpse {
                    death_generation: self.state.authoritative.life.recovery_generation,
                    corpse: self.state.authoritative.life.corpse?,
                },
            ));
        }
        self.planned_quest_static_join_owner(movement, locomotion)
    }

    pub(super) fn static_join_context(
        &self,
        movement: &PendingMovement,
        locomotion: wow_navigation::LocomotionMode,
    ) -> Option<wow_navigation::GroundPreviewContext> {
        self.static_join_owner(movement, locomotion)
            .map(|(context, _)| context)
    }

    fn static_join_semantic_scope_current(
        &self,
        movement: &PendingMovement,
        scope: StaticJoinScope,
        locomotion: wow_navigation::LocomotionMode,
    ) -> bool {
        self.static_join_owner(movement, locomotion)
            .is_some_and(|(context, owner)| {
                owner == scope.owner
                    && context.character == scope.context.character
                    && ValidityStamp {
                        state: context.stamp.state,
                        ..scope.context.stamp
                    } == context.stamp
            })
            && movement.runtime.id == scope.movement
            && movement.work.id == scope.work
            && movement.destination == scope.destination
            && movement.runtime.destination == scope.destination
            && movement.route_target() == scope.route_target
            && movement.acceptable_range == scope.acceptable_range
            && self
                .current_work
                .as_ref()
                .is_some_and(|work| work.id == scope.work && work.key == movement.work.key)
    }

    fn static_join_scope_current(
        &self,
        movement: &PendingMovement,
        scope: StaticJoinScope,
        locomotion: wow_navigation::LocomotionMode,
    ) -> bool {
        self.static_join_semantic_scope_current(movement, scope, locomotion)
            && movement
                .installed_route_evidence
                .is_some_and(|e| e.revision == scope.route_revision && e.matches(&self.state))
            && self.movement_controller.as_ref().is_some_and(|controller| {
                controller.installed_route_revision() == Some(scope.route_revision)
            })
    }

    fn static_join_owner_risk_current(&self, scope: StaticJoinScope) -> bool {
        match scope.owner {
            StaticJoinOwner::Corpse { corpse, .. } => self.safe_reclaim_position(
                EntityId(scope.context.character),
                scope.destination,
                corpse,
            ),
            StaticJoinOwner::PlannedQuest { .. } => true,
        }
    }

    fn static_join_failure_current(
        &self,
        movement: &PendingMovement,
        scope: StaticJoinScope,
        locomotion: wow_navigation::LocomotionMode,
    ) -> bool {
        if !self.static_join_scope_current(movement, scope, locomotion)
            || !self.static_join_owner_risk_current(scope)
        {
            return false;
        }
        // A changed environmental risk is not a failed static search.
        // Conservatively require the existing owned route to remain allowed.
        self.active_mover_position().is_some_and(|player| {
            movement.runtime.route.as_ref().is_some_and(|route| {
                self.ground_route_risk(movement, locomotion)
                    .allows_route(player, &route.points)
            })
        })
    }

    fn cancel_exact_static_join_job(&self, movement: &PendingMovement, scope: StaticJoinScope) {
        if let Some(job) = self.route_job.as_ref()
            && job.token.movement == movement.runtime.id
            && job.token.epoch == movement.runtime.epoch
            && matches!(&job.task, RoutePlanTask::StaticRouteJoin(join) if join.scope == scope)
        {
            job.cancellation.cancel();
        }
    }

    // A valid original center arrival takes precedence over the obsolete
    // optional routed endpoint. The ordinary arrival path still services
    // physical Stop and records the semantic visit, not quest credit.
    fn hand_back_static_quest_arrival(
        &self,
        movement: &mut PendingMovement,
        scope: StaticJoinScope,
    ) {
        self.cancel_exact_static_join_job(movement, scope);
        movement.static_route_join = Default::default();
        movement.last_step = None;
    }

    // A stale quest semantic owner is not an unsuccessful waypoint. Do not
    // charge its retry, or clear a competing newly selected quest focus.
    fn retire_stale_static_quest_route(&mut self, movement: &PendingMovement) {
        if movement.runtime.epoch == self.state.movement_epoch
            && let Some(position) = self.active_mover_position()
            && let Some(controller) = self.movement_controller.as_ref()
            && movement
                .installed_route_evidence
                .is_some_and(|e| controller.installed_route_revision() == Some(e.revision))
        {
            controller.invalidate_matching_route(position, movement.route_target());
        }
        if self.route_job.as_ref().is_some_and(|job| {
            job.token.movement == movement.runtime.id && job.token.epoch == movement.runtime.epoch
        }) {
            self.cancel_route_job();
        }
        self.clear_quest_search_focus(movement.work.id);
        self.local_vision.clear();
    }

    pub(super) async fn retire_stale_planned_static_join(&mut self) -> Option<bool> {
        let movement = self.pending_movement.as_ref()?;
        let scope = movement.static_route_join.pending.or_else(|| {
            movement
                .static_route_join
                .progress
                .as_ref()
                .map(|p| p.scope)
        })?;
        if !scope.owner.is_quest() {
            return None;
        }
        let locomotion = wow_navigation::LocomotionMode::from_server_flags(
            self.state.authoritative.control.mover.is_some(),
            self.active_movement_flags(),
        );
        if self.static_join_semantic_scope_current(movement, scope, locomotion)
            && self
                .active_mover_position()
                .is_some_and(|player| quest_search_arrived(player.point, scope.destination.point))
        {
            // A genuine current center arrival is possible even when an
            // authoritative correction invalidated the old route cursor.
            let mut movement = self.pending_movement.take().expect("current quest arrival");
            self.hand_back_static_quest_arrival(&mut movement, scope);
            self.pending_movement = Some(movement);
            return None;
        }
        if self.static_join_scope_current(movement, scope, locomotion) {
            return None;
        }
        let movement = self.pending_movement.take().expect("stale quest route");
        let mut running = true;
        if self.pending_owned_stop.is_none()
            && (movement.awaiting_progress || self.state.authoritative.position.moving)
        {
            self.stop_owned_movement(&movement, "static_quest_join_owner_changed")
                .await;
            running = self.last_dispatch != DispatchOutcome::TransportClosed;
        }
        self.retire_stale_static_quest_route(&movement);
        self.waiting("static quest join owner changed".into());
        Some(running)
    }

    pub(super) async fn begin_static_route_join(
        &mut self,
        mut movement: PendingMovement,
        origin: WorldPosition,
        context: wow_navigation::GroundPreviewContext,
        failure: wow_navigation::GroundRoutePreviewFailure,
        has_join_evidence: bool,
    ) -> bool {
        let scope = self
            .static_join_owner(&movement, wow_navigation::LocomotionMode::Ground)
            .zip(movement.installed_route_evidence)
            .map(|((_, owner), route)| StaticJoinScope {
                context,
                movement: movement.runtime.id,
                work: movement.work.id,
                owner,
                destination: movement.destination,
                route_target: movement.route_target(),
                acceptable_range: movement.acceptable_range,
                route_revision: route.revision,
                stop_client_time: 0,
                stop_state: self.state.stamp().state,
            });
        let eligible = has_join_evidence
            && scope.is_some_and(|scope| {
                self.static_join_scope_current(
                    &movement,
                    scope,
                    wow_navigation::LocomotionMode::Ground,
                ) && movement
                    .static_route_join
                    .allows_another(origin, scope.route_revision)
                    && self.static_join_owner_risk_current(scope)
            });
        self.stop_owned_movement(
            &movement,
            if eligible {
                "static_route_join_stop"
            } else {
                "route_prefix_static_blocked"
            },
        )
        .await;
        let driver_alive = self.last_dispatch != DispatchOutcome::TransportClosed;
        if eligible
            && driver_alive
            && let Some(stop) = self.pending_owned_stop.as_ref()
        {
            let mut scope = scope.expect("eligible current scope");
            scope.stop_client_time = stop.handoff.client_time;
            scope.stop_state = stop.handoff.stamp.state;
            movement.static_route_join.pending = Some(scope);
            movement.static_route_join.stop_confirmed = false;
            self.pending_movement = Some(movement);
            return true;
        }
        if movement.purpose == MovementPurpose::CorpseRun {
            if let Some(witness) = self.movement_controller.as_ref().and_then(|controller| {
                controller.remember_ground_obstruction(context, origin, &failure)
            }) {
                self.record_failed_corpse_approach(context, origin, movement.destination, witness);
            }
            self.release_failed_route(&movement);
        } else if driver_alive
            && scope.is_some_and(|scope| {
                self.static_join_scope_current(
                    &movement,
                    scope,
                    wow_navigation::LocomotionMode::Ground,
                )
            })
        {
            self.release_failed_route(&movement);
        } else {
            self.retire_stale_static_quest_route(&movement);
        }
        driver_alive
    }

    // Retire only invalid semantic scope; physical stop is independent and
    // remains until authoritative settlement.
    pub(super) fn expire_static_join_stop(&mut self) {
        if self.pending_owned_stop.is_some()
            && let Some(active) = self.pending_movement.as_ref()
            && let Some(scope) = active.static_route_join.pending
        {
            let locomotion = wow_navigation::LocomotionMode::from_server_flags(
                self.state.authoritative.control.mover.is_some(),
                self.active_movement_flags(),
            );
            if !self.static_join_scope_current(active, scope, locomotion)
                || !self.static_join_owner_risk_current(scope)
            {
                let movement = self.pending_movement.take().expect("stale static join");
                self.cancel_exact_static_join_job(&movement, scope);
                self.fail_static_route_join(&movement, "static route join scope changed", false);
            }
        }
    }

    pub(super) async fn finish_step_free_static_quest_join(
        &mut self,
        movement: &PendingMovement,
    ) -> Option<bool> {
        let scope = movement.static_route_join.progress.as_ref()?.scope;
        if !scope.owner.is_quest() {
            return None;
        }
        let locomotion = wow_navigation::LocomotionMode::from_server_flags(
            self.state.authoritative.control.mover.is_some(),
            self.active_movement_flags(),
        );
        let terminal = self.static_join_failure_current(movement, scope, locomotion);
        let mut running = true;
        if self.pending_owned_stop.is_none()
            && (movement.awaiting_progress || self.state.authoritative.position.moving)
        {
            self.stop_owned_movement(movement, "static_quest_join_step_free")
                .await;
            running = self.last_dispatch != DispatchOutcome::TransportClosed;
        }
        self.fail_static_route_join(movement, "static_quest_join_step_free", terminal);
        Some(running)
    }

    pub(super) fn retire_static_join_for_transfer(&mut self) {
        if self.pending_movement.as_ref().is_some_and(|movement| {
            movement.static_route_join.pending.is_some()
                || movement.static_route_join.progress.is_some()
        }) && let Some(movement) = self.pending_movement.take()
        {
            self.fail_static_route_join(&movement, "static_route_join_transfer", false);
        }
    }

    fn fail_static_route_join(&mut self, movement: &PendingMovement, reason: &str, terminal: bool) {
        self.diagnostic(DiagnosticStream::Navigation,"static_route_join_failed",json!({"movement_id":movement.runtime.id.0,"reason":reason,"destination":movement.destination,"route_target":movement.route_target(),"purpose":format!("{:?}",movement.purpose)}));
        if movement.purpose == MovementPurpose::CorpseRun || terminal {
            self.release_failed_route(movement);
        } else {
            self.retire_stale_static_quest_route(movement);
        }
        self.waiting(reason.into());
    }

    pub(super) async fn service_static_route_join(
        &mut self,
        mut movement: PendingMovement,
        player: WorldPosition,
        locomotion: wow_navigation::LocomotionMode,
        ground_risk: &ground_effect_route::GroundRouteRisk,
        use_3d_arrival: bool,
    ) -> bool {
        let scope = movement
            .static_route_join
            .pending
            .expect("pending static join");
        let Some(controller) = self.movement_controller.clone() else {
            self.fail_static_route_join(&movement, "static_route_join_no_controller", false);
            return true;
        };
        if !self.static_join_scope_current(&movement, scope, locomotion)
            || !self.static_join_owner_risk_current(scope)
        {
            self.fail_static_route_join(
                &movement,
                "static_route_join_scope_or_risk_changed",
                false,
            );
            return true;
        }
        if self.pending_owned_stop.is_some()
            || !movement.static_route_join.stop_confirmed
            || self.state.authoritative.position.moving
            || wow_state::position::has_movement_flags(self.state.authoritative.position.flags)
        {
            self.fail_static_route_join(
                &movement,
                "static_route_join_scope_or_risk_changed",
                false,
            );
            return true;
        }

        if scope.owner.is_quest() && quest_search_arrived(player.point, scope.destination.point) {
            // The semantic quest envelope may be reached before the selected
            // detour endpoint. Let ordinary arrival handle focus/history.
            self.hand_back_static_quest_arrival(&mut movement, scope);
            self.pending_movement = Some(movement);
            return true;
        }

        let maximum_step = movement_step_distance(
            self.state
                .authoritative
                .position
                .run_speed_yards_per_second
                .filter(|speed| speed.is_finite() && (0.1..=100.).contains(speed))
                .unwrap_or(BASE_RUN_SPEED_YARDS_PER_SECOND),
            None,
            Instant::now(),
            locomotion,
        );
        let current_request = wow_navigation::GroundStaticJoinRequest {
            context: wow_navigation::GroundPreviewContext {
                stamp: self.state.stamp(),
                character: scope.context.character,
            },
            current: player,
            destination: scope.route_target,
            maximum_step,
            acceptable_range: if scope.owner.is_quest() {
                DETOUR_RANGE
            } else {
                movement.acceptable_range
            },
            use_3d_arrival,
        };

        if let Some(job) = self.route_job.as_mut() {
            let current = job.token.movement == movement.runtime.id
                && job.token.epoch == movement.runtime.epoch
                && matches!(&job.task,RoutePlanTask::StaticRouteJoin(join)
                if join.scope==scope
                && wow_navigation::GroundStaticJoinRequest {
                    context: current_request.context,
                    ..join.request
                } == current_request);
            if !current {
                job.cancellation.cancel();
            }
            if !job.task.is_finished() {
                self.pending_movement = Some(movement);
                return true;
            }
            let job = self.route_job.take().unwrap();
            match job.task {
                RoutePlanTask::StaticRouteJoin(join) => {
                    let StaticJoinJob {
                        task,
                        request,
                        evidence,
                        failure,
                        ..
                    } = *join;
                    let result = task.await;
                    let exact = current
                        && !job.cancellation.is_cancelled()
                        && player == request.current
                        && self.static_join_scope_current(&movement, scope, locomotion)
                        && controller.static_join_evidence_is_current(current_request, &evidence);
                    if !exact {
                        self.fail_static_route_join(
                            &movement,
                            "static_route_join_result_stale",
                            false,
                        );
                        return true;
                    }
                    match result {
                        Ok(Ok(Some(candidate))) => {
                            if !self.static_join_owner_risk_current(scope)
                                || candidate
                                    .plan()
                                    .measurements(player)
                                    .is_none_or(|m| m.requested_route_target != scope.route_target)
                                || validate_route_candidate(
                                    candidate.plan(),
                                    player,
                                    ground_risk,
                                    movement.purpose,
                                    None,
                                )
                                .is_err()
                                || candidate
                                    .checked_segments()
                                    .iter()
                                    .any(|(from, next)| !ground_risk.allows_step(*from, *next))
                            {
                                self.fail_static_route_join(
                                    &movement,
                                    "static_route_join_latest_risk_rejected",
                                    false,
                                );
                                return true;
                            }
                            let points = candidate.plan().points().to_vec();
                            let cost = points.windows(2).map(|p| p[0].distance(p[1])).sum();
                            let checked_steps = candidate.checked_steps();
                            let via = candidate.via();
                            if !movement.runtime.replace_route(
                                wow_navigation::Route { points, cost },
                                self.state.movement_epoch,
                            ) {
                                self.fail_static_route_join(
                                    &movement,
                                    "static_route_join_install_rejected",
                                    false,
                                );
                                return true;
                            }
                            controller.install_route(candidate.into_plan(), player.point);
                            let revision = controller
                                .installed_route_revision()
                                .expect("installed checked joined route");
                            movement.installed_route_evidence = Some(InstalledRouteEvidence {
                                revision,
                                stamp: self.state.stamp(),
                                character: Some(scope.context.character),
                                mover: None,
                            });
                            movement.arc_progress = Default::default();
                            if let Some(arc) =
                                controller.route_arc_position(player, scope.route_target, revision)
                            {
                                movement.arc_progress.observe(
                                    arc,
                                    self.state.authoritative.position.provenance,
                                    false,
                                );
                            }
                            movement.static_route_join.progress = Some(StaticJoinProgress {
                                scope: StaticJoinScope {
                                    route_revision: revision,
                                    ..scope
                                },
                                arc_progress: movement.arc_progress.clone(),
                                forward_observed: false,
                                sent: None,
                            });
                            movement.static_route_join.pending = None;
                            movement.static_route_join.stop_confirmed = false;
                            movement.last_step = None;
                            movement.awaiting_progress = false;
                            movement.retry.last_progress_at = Instant::now();
                            self.local_vision.clear();
                            self.diagnostic(DiagnosticStream::Navigation,"static_route_join_installed",json!({"movement_id":movement.runtime.id.0,"revision":revision,"via":via,"checked_steps":checked_steps,"destination":movement.destination,"route_target":scope.route_target,"purpose":format!("{:?}",movement.purpose)}));
                            self.pending_movement = Some(movement);
                            return true;
                        }
                        Ok(Ok(None)) => {
                            if !scope.owner.is_quest()
                                && let Some(witness) = controller.remember_ground_obstruction(
                                    current_request.context,
                                    player,
                                    &failure,
                                )
                            {
                                self.record_failed_corpse_approach(
                                    current_request.context,
                                    player,
                                    scope.destination,
                                    witness,
                                );
                            }
                            self.fail_static_route_join(
                                &movement,
                                "static_route_join_candidates_exhausted",
                                true,
                            );
                            return true;
                        }
                        _ => {
                            self.fail_static_route_join(
                                &movement,
                                "static_route_join_planning_interrupted",
                                false,
                            );
                            return true;
                        }
                    }
                }
                RoutePlanTask::Ordinary(task) => {
                    let _ = task.await;
                }
                RoutePlanTask::Horizon(job) => {
                    let _ = job.task.await;
                }
            }
        }

        // The old cursor was kept solely for a fresh current post-stop check.
        // A changed pose never inherits the pre-stop anchor.
        let request = current_request;
        let (preview, evidence) = controller.preview_current_ground_prefix_for_static_join(request);
        let failure = match preview {
            Err(failure) if failure.static_obstruction => failure,
            Ok(measurement)
                if matches!(
                    measurement.completion,
                    wow_navigation::GroundPreviewCompletion::Horizon
                        | wow_navigation::GroundPreviewCompletion::Arrival
                ) =>
            {
                movement.static_route_join.pending = None;
                movement.static_route_join.stop_confirmed = false;
                movement.awaiting_progress = false;
                movement.last_step = None;
                self.pending_movement = Some(movement);
                return true;
            }
            _ => {
                self.fail_static_route_join(
                    &movement,
                    "static_route_join_no_current_static_witness",
                    false,
                );
                return true;
            }
        };
        let Some(evidence) = evidence else {
            self.fail_static_route_join(&movement, "static_route_join_no_positive_anchor", false);
            return true;
        };
        if !movement
            .static_route_join
            .allows_another(player, scope.route_revision)
        {
            self.fail_static_route_join(
                &movement,
                "static_route_join_repeat_without_observed_progress",
                true,
            );
            return true;
        }
        let Ok(permit) = controller.try_acquire_route_planning_slot() else {
            self.pending_movement = Some(movement);
            return true;
        };
        movement.static_route_join.origins.push(player);
        let cancellation = crate::runtime::CancellationToken::new();
        let worker_token = cancellation.clone();
        let worker_controller = controller.clone();
        let worker_evidence = evidence.clone();
        let risk = ground_risk.clone();
        let purpose = movement.purpose;
        let started_at = Instant::now();
        let task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            worker_controller.plan_static_obstruction_join(
                request,
                &worker_evidence,
                &|| worker_token.is_cancelled(),
                |plan, step| match step {
                    Some((from, next)) => risk.allows_step(from, next),
                    None => validate_route_candidate(plan, request.current, &risk, purpose, None)
                        .is_ok(),
                },
            )
        });
        self.route_job = Some(RoutePlanJob {
            post_turn: false,
            token: crate::movement::ReplanToken {
                movement: scope.movement,
                epoch: movement.runtime.epoch,
            },
            stamped: crate::runtime::Stamped {
                stamp: self.state.stamp(),
                value: player,
            },
            cancellation,
            started_at,
            turning_departure: None,
            giver_context: None,
            task: RoutePlanTask::StaticRouteJoin(Box::new(StaticJoinJob {
                task,
                scope,
                request,
                evidence,
                failure,
            })),
        });
        self.pending_movement = Some(movement);
        true
    }
}

#[derive(Default)]
struct EscapeFailures(Vec<WorldPosition>);

impl EscapeFailures {
    fn blocked(&self, destination: WorldPosition, _now: Instant) -> bool {
        self.0
            .iter()
            .any(|failed| nearby_escape_exit(*failed, destination))
    }

    fn record(&mut self, destination: WorldPosition, _now: Instant) {
        if !destination.point.is_finite() {
            return;
        }
        self.0
            .retain(|old| !(old.map == destination.map && old.point == destination.point));
        if self.0.len() >= MAX_ESCAPE_FAILURES {
            self.0.remove(0);
        }
        self.0.push(destination);
    }
}

fn nearby_escape_exit(a: WorldPosition, b: WorldPosition) -> bool {
    a.map == b.map
        && (a.point.x - b.point.x).hypot(a.point.y - b.point.y) <= ESCAPE_FAILURE_RADIUS
        && (a.point.z - b.point.z).abs() <= 5.
}

/// Reuse the encounter's bounded direction-rings and shared hazard/hostile
/// clearance. These are planner candidates, never a path or a movement step.
fn environmental_escape_candidates(
    start: WorldPosition,
    effects: &GroundEffects,
    combat_danger: &[Vec3],
) -> Vec<Vec3> {
    // The same three bounded rings also cover an observed large-radius
    // effect. Extend the search only by the minimum distance to the edge of
    // the areas touching the player; the shared route checks still reject
    // every unverified direction and endpoint.
    let nearest_exit = effects
        .areas
        .iter()
        .filter(|area| area.center.map == start.map)
        .map(|area| (area.radius_yards - area.center.point.distance(start.point)).max(0.))
        .fold(0.0_f32, f32::max);
    let offset = (nearest_exit + 2. - 8.).max(0.);
    let mut exits: Vec<_> = [8., 16., 32.]
        .into_iter()
        .flat_map(|radius| ring(start.point, radius + offset))
        .filter(|&point| {
            effects.environmental_exit(start, &[point])
                && escape_route_is_safe(start.point, &[point], combat_danger)
        })
        .collect();
    // Advisory order only. Actual plans and departures use fresh observations.
    exits.sort_by_key(|&point| {
        (
            !effects.route_exits_danger(start, &[point]),
            effects
                .exposure(start, &[point])
                .map_or((u64::MAX, u64::MAX), |e| (e.damage, e.inside_ms)),
        )
    });
    exits
}

// Count-bounded advisory avoidance evidence. Durable import retains its observed order.
use wow_infra::memory::durable::{
    DEATH_RISK_FLOOR_YARDS, DeathRiskRecord, MAX_DEATH_RISKS, death_risk_area_matches, wall_time_ms,
};

struct DeathRisk {
    entry: u32,
    position: WorldPosition,
    observed_at_ms: u64,
}

impl DeathRisk {
    fn matches(&self, entry: u32, position: WorldPosition) -> bool {
        death_risk_area_matches(self.entry, self.position, entry, position)
    }
}

fn confirmed_death_risk_owner(state: &wow_state::AuthoritativeState) -> Option<EntityId> {
    state
        .session
        .character_guid
        .filter(|id| state.session.in_world && *id != 0)
        .map(EntityId)
}

#[derive(Default)]
struct DeathRisks {
    owner: Option<EntityId>,
    recent: Vec<DeathRisk>,
}

impl DeathRisks {
    fn record(
        &mut self,
        owner: EntityId,
        entry: u32,
        position: WorldPosition,
        observed_at_ms: u64,
    ) {
        if entry == 0 || !position.point.is_finite() || observed_at_ms == 0 {
            return;
        }
        if self.owner != Some(owner) {
            self.recent.clear();
            self.owner = Some(owner);
        }
        let position = if let Some(index) = self
            .recent
            .iter()
            .position(|risk| risk.matches(entry, position))
        {
            // Preserve existing anchor and newer local evidence on reload.
            if self.recent[index].observed_at_ms >= observed_at_ms {
                return;
            }
            self.recent.remove(index).position
        } else {
            position
        };
        if self.recent.len() >= MAX_DEATH_RISKS {
            let oldest = self
                .recent
                .iter()
                .enumerate()
                .min_by_key(|(_, risk)| risk.observed_at_ms)
                .map(|(index, risk)| (index, risk.observed_at_ms));
            if let Some((index, oldest_observation)) = oldest {
                if oldest_observation > observed_at_ms {
                    return;
                }
                self.recent.remove(index);
            }
        }
        self.recent.push(DeathRisk {
            entry,
            position,
            observed_at_ms,
        });
    }

    fn matches(
        &self,
        owner: Option<EntityId>,
        entry: u32,
        position: Option<WorldPosition>,
        _now: Instant,
    ) -> bool {
        owner.is_some()
            && self.owner == owner
            && position.is_some_and(|position| {
                self.recent.iter().any(|risk| risk.matches(entry, position))
            })
    }
}

#[derive(Default)]
struct CasterEngagement {
    tried: bool,
    active: Option<(EntityId, u32)>,
}

impl CasterEngagement {
    fn observe(&mut self, confirmed_ended: bool) {
        if confirmed_ended {
            *self = Self::default();
        }
    }

    fn begin(&mut self, target: EntityId, spell: u32, _now: Instant) {
        self.tried = true;
        self.active = Some((target, spell));
    }
}

#[derive(Default)]
struct EscapePetRecall {
    attempted: bool,
    first_step: Option<(MovementId, WorldPosition, StateRevision)>,
}

#[derive(Default)]
struct EnvironmentalEscape {
    // Keep only exact previously exposed sources. An unrelated uncertain
    // replacement cannot inherit a confirmed environmental episode.
    sources: Vec<GroundEffectSource>,
    movement: Option<MovementId>,
    // A direct fire log supplies damage, not an area, center or radius.
    // The episode has one bounded departure attempt, not a persistent hazard.
    direct_fire: Option<DirectFireEscape>,
}

#[derive(Clone, Copy)]
struct DirectFireEscape {
    damage: EnvironmentalDamage,
    world_entry: StateRevision,
    stamp: ValidityStamp,
}

impl DirectFireEscape {
    fn matches(self, state: &crate::lane::state::LaneState) -> bool {
        let session = &state.authoritative.session;
        let current = state.stamp();
        session.in_world
            && !session.awaiting_world_entry
            && session.character_guid == Some(self.damage.victim.0)
            && session.world_entry_revision == Some(self.world_entry)
            && state
                .authoritative
                .position
                .player
                .is_some_and(|p| p.map == self.damage.map)
            && current
                == ValidityStamp {
                    state: current.state,
                    movement: current.movement,
                    ..self.stamp
                }
    }
}

impl EnvironmentalEscape {
    fn confirmed(&self) -> bool {
        !self.sources.is_empty() || self.direct_fire.is_some()
    }

    fn observe(&mut self, effects: &GroundEffects, position: Option<WorldPosition>) {
        self.sources.retain(|&source| {
            position.map_or_else(
                || effects.contains_source(source),
                |position| {
                    effects.source_position_risk(source, position)
                        != GroundEffectRisk::ClearOfObserved
                },
            )
        });
        if let Some(position) = position {
            for source in effects
                .confirmed_exposures(position)
                .map(|area| area.source())
            {
                if !self.sources.contains(&source) {
                    self.sources.push(source);
                }
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Safety {
    pub(super) encounter: Encounter,
    pub(super) corpse_target: Option<WorldPosition>,
    corpse_approach_failures: Vec<(
        CorpseApproachFailure,
        wow_navigation::GroundObstructionWitness,
    )>,
    release: Retry,
    death_requests: BTreeMap<ActionId, DeathRequestEvidence>,
    self_resurrection_attempted: bool,
    query: Retry,
    route: Retry,
    reclaim_stage: usize,
    ghost_observed: bool,
    protection: bool,
    last_corpse_route: Option<(WorldPosition, WorldPosition, Vec<Vec3>)>,
    escape_failures: EscapeFailures,
    escape_pet_recall: EscapePetRecall,
    environmental_escape: EnvironmentalEscape,
    death_risks: DeathRisks,
    caster_engagement: CasterEngagement,
    mode: &'static str,
    last_assessed: Option<Instant>,
    last_event: Option<(&'static str, Option<EntityId>, usize, usize)>,
}

#[derive(Clone, Copy)]
struct CorpseApproachFailure {
    context: wow_navigation::GroundPreviewContext,
    generation: u64,
    corpse: WorldPosition,
    origin: WorldPosition,
    destination: WorldPosition,
}

impl CorpseApproachFailure {
    fn matches(
        self,
        context: wow_navigation::GroundPreviewContext,
        generation: u64,
        corpse: WorldPosition,
        origin: WorldPosition,
    ) -> bool {
        self.context.character == context.character
            && ValidityStamp {
                state: context.stamp.state,
                ..self.context.stamp
            } == context.stamp
            && self.generation == generation
            && self.corpse == corpse
            && self.origin == origin
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DeathRequestKind {
    Release,
    Query,
}

#[derive(Clone, Copy)]
struct DeathRequestEvidence {
    kind: DeathRequestKind,
    generation: u64,
    context: EconomicReceiptContext,
}

#[derive(Default)]
struct Retry {
    attempts: usize,
}
impl Retry {
    fn record_sent(&mut self) {
        self.attempts += 1;
    }
}

impl MovementPurpose {
    pub(super) fn recovery(self) -> bool {
        matches!(
            self,
            Self::SurvivalApproach | Self::CorpseRun | Self::Escape | Self::TacticalReposition
        )
    }
    pub(super) fn checks_combat_route_risk(self) -> bool {
        matches!(self, Self::Escape | Self::TacticalReposition)
    }
}

impl Safety {
    pub(super) fn reset_session(&mut self) {
        let death_risks = std::mem::take(&mut self.death_risks);
        *self = Self {
            death_risks,
            ..Self::default()
        };
    }

    pub(super) fn confirm_reconnect_character(&mut self, character: EntityId) {
        if character == EntityId(0) || self.death_risks.owner != Some(character) {
            self.forget_death_risks();
        }
    }

    pub(super) fn forget_death_risks(&mut self) {
        self.death_risks = Default::default();
    }

    pub(super) fn reconnect_death_risk_count(
        &self,
        state: &wow_state::AuthoritativeState,
        _now: Instant,
    ) -> usize {
        let owner = confirmed_death_risk_owner(state);
        if owner.is_none() || self.death_risks.owner != owner {
            return 0;
        }
        self.death_risks.recent.len()
    }

    pub(super) fn record_death(
        &mut self,
        state: &wow_state::AuthoritativeState,
    ) -> Vec<DeathRiskRecord> {
        let Some((player, at)) = confirmed_death_risk_owner(state).zip(state.position.player)
        else {
            return Vec::new();
        };
        let observed_at = wall_time_ms();
        let mut durable = Vec::new();
        for enemy in state.entities.0.values().filter(|enemy| {
            enemy.id != player
                && enemy.kind == wow_state::entities::EntityKind::Unit
                && !enemy.is_dead()
                && enemy.target == Some(player)
        }) {
            if let Some(position) = enemy.position
                && position.map == at.map
                && (position.point.z - at.point.z).abs() <= DEATH_RISK_FLOOR_YARDS
                && Yards::between(at.point, position.point)
                    .is_some_and(|distance| distance.0 <= 40.)
            {
                self.death_risks
                    .record(player, enemy.entry, position, observed_at);
                // Local avoidance may use operational pose; persistence requires
                // actual server pose plus observed hostile targeting evidence.
                if state.position.provenance.is_server()
                    && enemy.hostile
                    && let Some(record) =
                        DeathRiskRecord::observed(enemy.entry, position, observed_at)
                    && durable.len() < MAX_DEATH_RISKS
                {
                    durable.push(record);
                }
            }
        }
        durable
    }

    pub(super) fn restore_death_risks(
        &mut self,
        character: u64,
        records: Vec<DeathRiskRecord>,
        _now: Instant,
    ) {
        let wall_now = wall_time_ms();
        for record in records.into_iter().take(MAX_DEATH_RISKS) {
            if record.valid_at(wall_now) {
                self.death_risks.record(
                    EntityId(character),
                    record.entry,
                    record.position,
                    record.observed_at_ms,
                );
            }
        }
    }

    pub(super) fn transition(
        &mut self,
        status: PlayerLifeStatus,
        previous: Option<PlayerLifeStatus>,
    ) {
        match status {
            PlayerLifeStatus::Dead | PlayerLifeStatus::Ghost => {
                if !previous.is_some_and(PlayerLifeStatus::requires_recovery) {
                    self.encounter = Encounter::default();
                    self.last_assessed = None;
                    self.escape_failures = EscapeFailures::default();
                    self.escape_pet_recall = EscapePetRecall::default();
                    self.environmental_escape = EnvironmentalEscape::default();
                    self.caster_engagement = CasterEngagement::default();
                    self.release = Retry::default();
                    self.death_requests.clear();
                    self.self_resurrection_attempted = false;
                    self.query = Retry::default();
                    self.reset_route();
                    self.mode = "death_recovery";
                    self.protection = false;
                    self.ghost_observed = false;
                }
                if status == PlayerLifeStatus::Ghost {
                    self.ghost_observed = true;
                }
            }
            PlayerLifeStatus::Alive
                if previous.is_some_and(PlayerLifeStatus::requires_recovery) =>
            {
                self.protection = true;
                self.ghost_observed = false;
                self.mode = "recover";
                self.reset_route();
            }
            _ => {}
        }
    }
    pub(super) fn reset_route(&mut self) {
        self.corpse_target = None;
        self.corpse_approach_failures.clear();
        self.route = Retry::default();
        self.reclaim_stage = 0;
        self.last_corpse_route = None;
    }
    fn reclaim_radius(&self) -> f32 {
        [32., 18., 10., 5.][self.reclaim_stage]
    }
    pub(super) fn retry_closer(&mut self, _now: Instant) -> bool {
        if self.reclaim_radius() <= 5. {
            return false;
        }
        self.reclaim_stage += 1;
        self.last_corpse_route = None;
        self.route = Retry::default();
        true
    }
    pub(super) fn self_resurrection_untried(&self) -> bool {
        self.release.attempts == 0 && !self.self_resurrection_attempted
    }
    pub(super) fn self_resurrection_waiting(&self, _now: Instant) -> bool {
        false
    }
    pub(super) fn note_self_resurrection(&mut self, _now: Instant) {
        self.self_resurrection_attempted = true;
    }
    pub(super) fn release_due(&mut self, _now: Instant) -> bool {
        self.release.attempts == 0
    }
    pub(super) fn query_due(&mut self, _now: Instant) -> bool {
        self.query.attempts == 0
    }
    pub(super) fn note_death_request_sent(
        &mut self,
        kind: DeathRequestKind,
        action: ActionId,
        state: &LaneState,
    ) {
        let retry = match kind {
            DeathRequestKind::Release => &mut self.release,
            DeathRequestKind::Query => &mut self.query,
        };
        retry.record_sent();
        self.death_requests.insert(
            action,
            DeathRequestEvidence {
                kind,
                generation: state.authoritative.life.recovery_generation,
                context: EconomicReceiptContext::capture(state),
            },
        );
    }

    pub(super) fn death_request_transport_result(
        &mut self,
        action: ActionId,
        accepted: bool,
        state: &LaneState,
        phase: PlayerLifeStatus,
    ) {
        let Some(evidence) = self.death_requests.remove(&action) else {
            return;
        };
        let phase_matches = matches!(
            (evidence.kind, phase),
            (DeathRequestKind::Release, PlayerLifeStatus::Dead)
                | (DeathRequestKind::Query, PlayerLifeStatus::Ghost)
        );
        if accepted
            || !phase_matches
            || evidence.generation != state.authoritative.life.recovery_generation
            || !evidence.context.matches(state)
        {
            return;
        }
        let retry = match evidence.kind {
            DeathRequestKind::Release => &mut self.release,
            DeathRequestKind::Query => &mut self.query,
        };
        retry.attempts = retry.attempts.saturating_sub(1);
        // Only explicit exact rejection rearms this phase.
    }

    pub(super) fn release_exhausted(&self) -> bool {
        self.release.attempts > 0
    }
    pub(super) fn query_exhausted(&self) -> bool {
        self.query.attempts > 0
    }

    pub(super) fn settled(&self, _now: Instant) -> bool {
        self.ghost_observed
    }

    pub(super) fn post_death_protected(&self) -> bool {
        self.protection
    }

    fn refresh_post_death_protection(&mut self, snapshot: &Snapshot) -> bool {
        if !self.protection {
            return false;
        }
        use wow_policy::maintenance::{PlayerRecoveryKind, player_recovery_target_reached};
        let ready = confirmed_death_risk_owner(&snapshot.state)
            .and_then(|owner| snapshot.state.entities.0.get(&owner))
            .is_some_and(|player| {
                player.health.is_some_and(|(current, maximum)| {
                    maximum > 0
                        && player_recovery_target_reached(
                            PlayerRecoveryKind::Food,
                            current,
                            maximum,
                        )
                }) && match player.power_type {
                    Some(0) => player.power.is_some_and(|(current, maximum)| {
                        maximum > 0
                            && player_recovery_target_reached(
                                PlayerRecoveryKind::Drink,
                                current,
                                maximum,
                            )
                    }),
                    Some(_) => true,
                    None => false,
                }
            });
        if ready {
            self.protection = false;
        }
        self.protection
    }

    pub(super) fn status(&self) -> Value {
        let mut data = json!(self.encounter);
        data["mode"] = json!(self.mode);
        data["environmental_escape"] = json!(self.environmental_escape.confirmed());
        let now = Instant::now();
        data["assessment_age_ms"] = json!(
            self.last_assessed
                .map(|at| now.saturating_duration_since(at).as_millis())
        );
        data["failed_escape_exits"] = json!(
            self.escape_failures
                .0
                .iter()
                .map(|destination| json!({"destination": destination}))
                .collect::<Vec<_>>()
        );
        data["post_death_protection"] = json!(self.protection);
        data
    }
}

impl LaneEngine {
    pub(super) fn try_caster_reposition(
        &mut self,
        snapshot: &Snapshot,
        target: EntityId,
        command: &GameplayCommand,
    ) -> bool {
        let GameplayCommand::Cast {
            spell,
            target: Some(cast_target),
        } = command
        else {
            return false;
        };
        let now = Instant::now();
        if *cast_target != target
            || self.safety.caster_engagement.tried
            || self.pending_movement.is_some()
            || self.pending_facing.is_some()
            || self.pending_dismount.is_some()
            || self.observed_mounted() == Some(true)
            || !self.state.mission.permissions.contains(PermissionSet::MOVE)
            || self
                .movement_controller
                .as_ref()
                .is_none_or(|controller| !controller.has_navigation_data())
        {
            return false;
        }
        let Some(destination) = wow_policy::combat::survival::caster_reposition_destination(
            snapshot,
            &self.safety.encounter,
            command,
        ) else {
            return false;
        };
        self.safety.caster_engagement.begin(target, *spell, now);
        let work = self.set_work(QuestWorkKey::TravelToObjective {
            quest: 0,
            objective: 0,
            destination,
        });
        self.queue_world_movement(
            destination,
            1.,
            None,
            PlanOrigin::Recovery,
            work,
            MovementPurpose::TacticalReposition,
        );
        self.diagnostic(
            DiagnosticStream::Transition,
            "combat_tactical_reposition",
            json!({"target": target, "destination": destination}),
        );
        true
    }

    fn tactical_still_viable(
        &self,
        snapshot: &Snapshot,
        encounter: &Encounter,
        _now: Instant,
    ) -> bool {
        self.safety
            .caster_engagement
            .active
            .is_some_and(|(target, _)| {
                wow_policy::combat::survival::caster_reposition_context(snapshot, encounter)
                    .is_some_and(|(_, threat)| threat.id == target)
                    && self.pending_movement.as_ref().is_some_and(|movement| {
                        self.tactical_cast_envelope_contains(
                            movement.destination.map,
                            &[movement.destination.point],
                        )
                    })
            })
    }

    /// A target can move while its pet engagement is still valid. Keep the
    /// committed route and each step within the selected cast's live envelope.
    pub(super) fn tactical_cast_envelope_contains(&self, map: u32, points: &[Vec3]) -> bool {
        let Some((target, spell)) = self.safety.caster_engagement.active else {
            return false;
        };
        let Some(enemy) = self
            .state
            .authoritative
            .entities
            .0
            .get(&target)
            .and_then(|entity| entity.position)
            .filter(|position| position.map == map && position.point.is_finite())
        else {
            return false;
        };
        let Some((minimum, maximum)) = wow_policy::combat::spells::range_for(spell, true) else {
            return false;
        };
        !points.is_empty()
            && points.iter().all(|point| {
                let distance = point.distance(enemy.point);
                distance >= minimum && distance <= maximum
            })
    }

    pub(super) fn refresh_tactical_reposition(&mut self) -> bool {
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        let now = Instant::now();
        let player = confirmed_death_risk_owner(&snapshot.state);
        let protected = self.safety.refresh_post_death_protection(&snapshot);
        let encounter = assess(
            &snapshot,
            |entry, at| self.safety.death_risks.matches(player, entry, at, now),
            protected,
        );
        if !self.tactical_still_viable(&snapshot, &encounter, now) {
            return false;
        }
        self.safety.encounter.escape_danger = encounter.escape_danger;
        true
    }

    pub(super) async fn maybe_recall_pet_after_escape_step(
        &mut self,
        position: WorldPosition,
    ) -> bool {
        if self.safety.escape_pet_recall.attempted {
            return true;
        }
        let Some(movement) = self
            .pending_movement
            .as_ref()
            .filter(|movement| movement.purpose == MovementPurpose::Escape)
        else {
            return true;
        };
        let id = movement.runtime.id;
        let recorded = self.safety.escape_pet_recall.first_step;
        let Some((earlier_id, start, revision)) = recorded else {
            self.safety.escape_pet_recall.first_step =
                Some((id, position, self.state.authoritative.revision));
            return true;
        };
        if earlier_id != id {
            self.safety.escape_pet_recall.first_step =
                Some((id, position, self.state.authoritative.revision));
            return true;
        }
        // Do not issue pet movement merely because a player move was queued:
        // also require a newer, matching-mover position that progressed.
        if movement
            .progress_revision
            .is_none_or(|actual| actual <= revision)
            || start.map != position.map
            || !Yards::between(start.point, position.point)
                .is_some_and(|distance| distance.0 >= 0.35)
        {
            return true;
        }
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        let Some(pet) = wow_policy::combat::pets::escape_recall_pet(&snapshot) else {
            return true;
        };
        self.safety.escape_pet_recall.attempted = true;
        let running = self
            .propose_command(GameplayCommand::PetFollow { pet }, false)
            .await;
        if running {
            // Movement accounting belongs to the primary move, not the
            // optional follow that follows it through the same fence.
            self.last_dispatch = DispatchOutcome::Sent;
        }
        running
    }

    /// Completing a real combat escape leg is not a failed route retry.
    /// Release the planning cooldown only for operational progress under
    /// current direct pressure; the normal safety tick still chooses whether
    /// continuing escape is necessary and validates the new route.
    pub(super) fn completed_combat_escape_leg(&mut self, movement: &PendingMovement) -> bool {
        if movement.purpose != MovementPurpose::Escape
            || self.owns_environmental_escape(movement)
            || (movement.lifecycle.projected.is_none() && movement.lifecycle.observed.is_none())
        {
            return false;
        }
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        if wow_policy::combat::engagement::attackers(&snapshot).is_empty() {
            return false;
        }
        true
    }

    pub(super) fn record_failed_escape_exit(&mut self, destination: WorldPosition) {
        self.safety
            .escape_failures
            .record(destination, Instant::now());
    }

    pub(super) fn death_status(&self) -> Value {
        let life = &self.state.authoritative.life;
        json!({"state":format!("{:?}",self.player_life_status()),"generation":life.recovery_generation,
        "corpse":{"position":life.corpse,"reclaim_ready_ms":life.reclaim_ready_at_ms,"destination":self.pending_movement.as_ref().filter(|m|m.purpose==MovementPurpose::CorpseRun).map(|m|m.destination)},
        "release_attempts":self.safety.release.attempts,"query_attempts":self.safety.query.attempts,
        "route_attempts":self.safety.route.attempts,"reclaim_attempts":self.corpse_reclaim_attempts,"reclaim_radius":self.safety.reclaim_radius()})
    }

    fn safety_route(
        &mut self,
        purpose: MovementPurpose,
        destinations: Vec<Vec3>,
        acceptable_range: f32,
    ) -> bool {
        self.refresh_owned_stop();
        if self.pending_owned_stop.is_some() {
            return false;
        }
        let Some((&point, others)) = destinations.split_first() else {
            return false;
        };
        let destination = self.local_world_position(point);
        let previous_movement = self.pending_movement.as_ref().map(|m| m.runtime.id);
        let previous_work = self.current_work.clone();
        let work = self.set_work(QuestWorkKey::TravelToObjective {
            quest: 0,
            objective: 0,
            destination,
        });
        self.queue_movement(
            point,
            acceptable_range,
            None,
            PlanOrigin::Recovery,
            work,
            purpose,
        );
        if let Some(m) = self.pending_movement.as_mut()
            && Some(m.runtime.id) != previous_movement
            && m.purpose == purpose
            && m.runtime.epoch == self.state.movement_epoch
            && m.resume_origin == PlanOrigin::Recovery
        {
            m.alternate_destinations = others.to_vec();
            true
        } else {
            self.current_work = previous_work;
            false
        }
    }

    pub(super) fn safe_reclaim_position(
        &self,
        player: EntityId,
        position: WorldPosition,
        corpse: WorldPosition,
    ) -> bool {
        let state = &self.state.authoritative;
        let entities = &state.entities.0;
        let owner = confirmed_death_risk_owner(state).filter(|owner| *owner == player);
        let now = Instant::now();
        position.map == corpse.map
            && position.point.distance(corpse.point) <= self.safety.reclaim_radius()
            && corpse_reclaim_is_safe(entities, player, position)
            && !entities.values().any(|e| {
                !e.is_dead()
                    && (e.target == Some(player)
                        || (e.kind == wow_state::entities::EntityKind::Unit
                            && self
                                .safety
                                .death_risks
                                .matches(owner, e.entry, e.position, now)))
                    && e.position.is_some_and(|p| {
                        p.map == position.map
                            && p.point.distance(position.point) < CORPSE_HOSTILE_CLEARANCE_YARDS
                    })
            })
    }

    pub(super) fn record_failed_corpse_approach(
        &mut self,
        context: wow_navigation::GroundPreviewContext,
        origin: WorldPosition,
        destination: WorldPosition,
        witness: wow_navigation::GroundObstructionWitness,
    ) {
        let Some(corpse) = self.state.authoritative.life.corpse else {
            return;
        };
        let generation = self.state.authoritative.life.recovery_generation;
        let failures = &mut self.safety.corpse_approach_failures;
        failures.retain(|(failed, _)| failed.matches(context, generation, corpse, origin));
        if failures.iter().any(|(failed, _)| {
            failed.destination.map == destination.map
                && failed.destination.point == destination.point
        }) {
            return;
        }
        if failures.len() >= MAX_CORPSE_APPROACH_FAILURES {
            return;
        }
        failures.push((
            CorpseApproachFailure {
                context,
                generation,
                corpse,
                origin,
                destination,
            },
            witness,
        ));
    }

    pub(super) fn route_to_corpse(
        &mut self,
        player: EntityId,
        from: WorldPosition,
        corpse: WorldPosition,
    ) {
        if self.pending_movement.is_some() || self.pending_owned_stop.is_some() {
            return;
        }
        let Some(controller) = self.movement_controller.as_ref() else {
            return;
        };
        let context = wow_navigation::GroundPreviewContext {
            stamp: self.state.stamp(),
            character: player.0,
        };
        let generation = self.state.authoritative.life.recovery_generation;
        self.safety
            .corpse_approach_failures
            .retain(|(failed, witness)| {
                failed.matches(context, generation, corpse, from)
                    && controller.revalidate_ground_obstruction(*witness, context, from)
            });
        let failed = &self.safety.corpse_approach_failures;
        let mut points: Vec<_> = ring(corpse.point, self.safety.reclaim_radius() - 4.)
            .chain(std::iter::once(corpse.point))
            .filter_map(|point| {
                controller
                    .project_grounded_waypoint(WorldPosition { point, ..corpse })
                    .ok()
            })
            .filter(|&p| self.safe_reclaim_position(player, p, corpse))
            .filter(|p| {
                !failed.iter().any(|(failed, _)| {
                    failed.destination.map == p.map && failed.destination.point == p.point
                })
            })
            .map(|p| p.point)
            .collect();
        points.sort_by(|a, b| from.point.distance(*a).total_cmp(&from.point.distance(*b)));
        let key = (from, corpse, points.clone());
        if self.safety.last_corpse_route.as_ref() == Some(&key) {
            return;
        }
        if self.safety_route(MovementPurpose::CorpseRun, points, 3.) {
            self.safety.last_corpse_route = Some(key);
            self.safety.corpse_target = Some(corpse);
            self.safety.route.record_sent();
        }
        self.diagnostic(
            DiagnosticStream::Transition,
            "death_route",
            self.death_status(),
        );
    }

    pub(super) fn owns_environmental_escape(&self, movement: &PendingMovement) -> bool {
        movement.purpose == MovementPurpose::Escape
            && self.safety.environmental_escape.movement == Some(movement.runtime.id)
    }

    /// Only an observed area grants the mapped environmental route policy.
    /// A damage-only attempt uses the ordinary checked escape policy.
    pub(super) fn owns_mapped_environmental_escape(&self, movement: &PendingMovement) -> bool {
        self.owns_environmental_escape(movement)
            && self.safety.environmental_escape.direct_fire.is_none()
    }

    /// Accept a new reduced server event, not a historical snapshot. A
    /// repeated damage packet never cancels its own ongoing departure.
    pub(super) fn observe_environmental_damage(&mut self) -> bool {
        let state = &self.state.authoritative;
        let Some(damage) = state.last_environmental_damage else {
            return false;
        };
        self.diagnostic(
            DiagnosticStream::Transition,
            "environmental_damage_observed",
            json!({"damage": damage, "position": state.position.player,
                "position_provenance": state.position.provenance}),
        );
        if damage.kind != EnvironmentalDamageKind::Fire
            || damage.amount == 0
            || self.safety.environmental_escape.confirmed()
            || !self.state.runnable()
            || self.state.activation != ActivationStage::Act
            || self.world_transfer_held
            || self.player_life_status() != PlayerLifeStatus::Alive
        {
            return false;
        }
        let Some(world_entry) = state.session.world_entry_revision else {
            return false;
        };
        let attempt = DirectFireEscape {
            damage,
            world_entry,
            stamp: self.state.stamp(),
        };
        if !attempt.matches(&self.state) {
            return false;
        }
        self.safety.environmental_escape.direct_fire = Some(attempt);
        true
    }

    pub(super) fn direct_fire_escape_pending(&self) -> bool {
        self.safety
            .environmental_escape
            .direct_fire
            .is_some_and(|attempt| attempt.matches(&self.state))
    }

    /// Ownership, mission, permission and world fences revoke this episode
    /// without a movement command. An unrelated route (including ordinary
    /// combat escape) is never discarded simply because an old tag exists.
    pub(super) fn clear_environmental_escape(&mut self) {
        if let Some(movement) = self
            .pending_movement
            .as_ref()
            .filter(|m| self.owns_environmental_escape(m))
        {
            let id = movement.runtime.id;
            let work = movement.work.id;
            if self
                .route_job
                .as_ref()
                .is_some_and(|job| job.token.movement == id)
            {
                self.cancel_route_job();
            }
            self.pending_movement = None;
            if self
                .current_work
                .as_ref()
                .is_some_and(|current| current.id == work)
            {
                self.current_work = None;
            }
        }
        self.safety.environmental_escape = EnvironmentalEscape::default();
        if self.safety.mode == "environmental_escape" {
            self.safety.mode = "";
            self.safety.encounter = Encounter::default();
            self.safety.last_event = None;
            self.safety.last_assessed = None;
        }
    }

    fn environmental_ground_control(&self, snapshot: &Snapshot) -> bool {
        let state = &snapshot.state;
        let locomotion = wow_navigation::LocomotionMode::from_server_flags(
            state.control.mover.is_some(),
            state.position.flags,
        );
        state.control.mover.is_none()
            && state
                .position
                .player
                .is_some_and(|position| position.point.is_finite())
            && !self.transport_passenger_hold(self.pending_movement.as_ref())
            && locomotion == wow_navigation::LocomotionMode::Ground
            && !locomotion.blocks_ground_steps(state.position.flags)
    }

    async fn relinquish_environmental_movement(
        &mut self,
        ground_control: bool,
        reason: &'static str,
    ) -> bool {
        let mut running = true;
        if ground_control {
            running = self
                .stop_active_movement_for_handoff(reason)
                .await
                .driver_alive();
        } else if self.pending_movement.is_some() {
            // Passenger/airborne/controlled mover observations are not proof
            // that a grounded stop is valid. Cancel only our local route lease.
            self.cancel_route_job();
            self.pending_movement = None;
            self.current_work = None;
        }
        self.safety.environmental_escape.movement = None;
        running
    }

    async fn preempt_work_for_environmental_escape(&mut self, now: Instant) {
        self.finish_debug_action("cancelled", "environmental_danger");
        self.finish_pending_facing("cancelled", "environmental_danger");
        self.cancel_travel_recovery(now);
        if let Some(active) = self.active_player_recovery.take() {
            self.defer_maintenance((active.selection.spell, active.selection.player));
            self.last_maintenance_status = Some("player_recovery_preempted".into());
        }
        self.pending_quest_action = None;
        self.fishing = Default::default();
        self.pending_dismount = None;
        self.safety.caster_engagement.active = None;
        self.cancel_owned_gift_trade().await;
    }

    async fn protect_moving_escape(&mut self, snapshot: &Snapshot) {
        if !self.player_is_on_foot() {
            return;
        }
        let Some(spell) =
            wow_policy::combat::selector::moving_protection(snapshot, Millis::wall_clock_now().0)
        else {
            return;
        };
        if self.combat_evidence.blocks_spell(spell) {
            return;
        }
        let proposed = ProposedAction {
            id: ActionId(self.next_action),
            task: TaskId(self.next_task),
            origin: PlanOrigin::SystemPolicy,
            stamp: self.state.stamp(),
            command: GameplayCommand::Cast {
                spell,
                target: snapshot.state.session.character_guid.map(EntityId),
            },
        };
        if let ValidationOutcome::Sendable(action) =
            finalize(snapshot, self.validation_context(), proposed)
        {
            self.next_action = self.next_action.wrapping_add(1).max(1);
            self.next_task = self.next_task.wrapping_add(1).max(1);
            self.send_validated_action_with_stop_policy(action, false)
                .await;
        }
    }

    fn publish_environmental_encounter(&mut self, encounter: Encounter, now: Instant) {
        self.safety.encounter = encounter;
        self.safety.mode = "environmental_escape";
        self.safety.last_assessed = Some(now);
        let event = (
            self.safety.mode,
            self.safety.encounter.attackers.first().map(|a| a.id),
            self.safety.encounter.player,
            self.safety.encounter.companions,
        );
        if self.safety.last_event != Some(event) {
            self.safety.last_event = Some(event);
            self.diagnostic(
                DiagnosticStream::Transition,
                "combat_survival_decision",
                self.safety.status(),
            );
        }
    }

    /// An environmental log has no source geometry. Try one short, bounded
    /// departure through the same route planner used for combat escape. A
    /// successful movement receipt does not establish the fire is gone.
    /// Without a verified route, yield rather than waiting on invented area
    /// evidence. Only a NEW harmful fire event can start another attempt.
    async fn tick_direct_fire_escape(
        &mut self,
        snapshot: &Snapshot,
        effects: &GroundEffects,
        ground_control: bool,
    ) -> Option<bool> {
        if !self.direct_fire_escape_pending()
            || self.player_life_status() != PlayerLifeStatus::Alive
            || !self.state.runnable()
            || self.state.activation != ActivationStage::Act
            || self.world_transfer_held
        {
            self.clear_environmental_escape();
            return None;
        }
        if !ground_control
            || !self.state.mission.permissions.contains(PermissionSet::MOVE)
            || self
                .movement_controller
                .as_ref()
                .is_none_or(|c| !c.has_navigation_data())
        {
            // Do not retire an unrelated route or issue a stop for a mover
            // over which the bot lacks grounded control.
            if self
                .pending_movement
                .as_ref()
                .is_some_and(|m| self.owns_environmental_escape(m))
            {
                let running = self
                    .relinquish_environmental_movement(
                        ground_control,
                        "environmental fire departure lost ground control",
                    )
                    .await;
                self.clear_environmental_escape();
                return (!running).then_some(false);
            }
            self.clear_environmental_escape();
            return None;
        }
        let route_owned = self
            .pending_movement
            .as_ref()
            .is_some_and(|m| self.owns_environmental_escape(m));
        if self.safety.environmental_escape.movement.is_some() && !route_owned {
            // An ended or exhausted route is not proof of a cleared area.
            self.clear_environmental_escape();
            return None;
        }
        let now = Instant::now();
        let position = snapshot.state.position.player?;
        let protected = self.safety.refresh_post_death_protection(snapshot);
        let owner = confirmed_death_risk_owner(&snapshot.state);
        let mut encounter = assess(
            snapshot,
            |entry, position| self.safety.death_risks.matches(owner, entry, position, now),
            protected,
        );
        encounter.decision = "flee";
        encounter.reason = "environmental_fire_damage";
        if route_owned {
            // Refresh hostile-route evidence even if the damage-only escape
            // is already underway; a newly observed threat can invalidate
            // a previously admitted continuation without replacing the lease.
            encounter
                .escape_routes
                .clone_from(&self.safety.encounter.escape_routes);
            self.publish_environmental_encounter(encounter, now);
            self.protect_moving_escape(snapshot).await;
            return Some(true);
        }
        // Eight yards is the existing smallest departure ring, NOT an
        // estimate of the size or location of a fire. All candidates retain
        // the normal grounded route, step and receipt validation.
        let candidates = ring(position.point, 8.)
            .filter(|&point| {
                effects.allows_ground_route(position, &[point], true)
                    && escape_route_is_safe(position.point, &[point], &encounter.escape_danger)
                    && !self
                        .safety
                        .escape_failures
                        .blocked(WorldPosition { point, ..position }, now)
            })
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            self.clear_environmental_escape();
            self.waiting("no candidate for a checked environmental fire departure".into());
            return None;
        }
        encounter.escape_routes.clone_from(&candidates);
        self.publish_environmental_encounter(encounter, now);
        self.refresh_owned_stop();
        if self.pending_owned_stop.is_some() {
            // The existing physical stop fence requires exact receipt
            // evidence. Compatible work may continue if it is unresolved.
            // Do not repeatedly retire new local work or re-arm the stop.
            return self.service_owned_stop().await;
        }
        self.preempt_work_for_environmental_escape(now).await;
        if self.pending_movement.is_some()
            && !self
                .relinquish_environmental_movement(
                    ground_control,
                    "environmental fire damage took control",
                )
                .await
        {
            return Some(false);
        }
        self.refresh_owned_stop();
        if self.pending_owned_stop.is_some() {
            return Some(true);
        }
        if self.safety_route(MovementPurpose::Escape, candidates, 0.75) {
            self.safety.environmental_escape.movement =
                self.pending_movement.as_ref().map(|m| m.runtime.id);
            Some(true)
        } else {
            self.clear_environmental_escape();
            None
        }
    }

    pub(super) async fn tick_environmental_safety(&mut self, snapshot: &Snapshot) -> Option<bool> {
        let now = Instant::now();
        let effects = observed_hostile_ground_effects(snapshot, Millis::wall_clock_now().0);
        let position = snapshot
            .state
            .position
            .player
            .filter(|p| p.point.is_finite());
        let risk = position.map_or(GroundEffectRisk::Unknown, |p| effects.position_risk(p));
        let mut owned_escape = self
            .pending_movement
            .as_ref()
            .is_some_and(|m| self.owns_environmental_escape(m));
        let ground_control = self.environmental_ground_control(snapshot);
        self.safety.environmental_escape.observe(&effects, position);
        if self.safety.environmental_escape.direct_fire.is_some() {
            if self.safety.environmental_escape.sources.is_empty() {
                return self
                    .tick_direct_fire_escape(snapshot, &effects, ground_control)
                    .await;
            }
            // Actual mapped exposure supersedes the damage-only attempt.
            // It must acquire its own route through the existing stop fence.
            if self.player_life_status() == PlayerLifeStatus::Alive
                && self.state.runnable()
                && self.state.activation == ActivationStage::Act
                && !self.world_transfer_held
            {
                self.safety.environmental_escape.direct_fire = None;
                self.safety.last_event = None;
                if owned_escape {
                    if !self
                        .relinquish_environmental_movement(
                            ground_control,
                            "mapped environmental exposure superseded fire departure",
                        )
                        .await
                    {
                        return Some(false);
                    }
                    owned_escape = false;
                }
            } else {
                self.clear_environmental_escape();
                return None;
            }
        }
        if !self.safety.environmental_escape.confirmed() {
            let running = !owned_escape
                || self
                    .relinquish_environmental_movement(
                        ground_control,
                        "environmental exposure cleared",
                    )
                    .await;
            self.clear_environmental_escape();
            return (!running).then_some(false);
        }
        if self.player_life_status() != PlayerLifeStatus::Alive
            || !snapshot.state.session.in_world
            || !self.state.runnable()
            || self.state.activation != ActivationStage::Act
        {
            return Some(true);
        }
        self.preempt_work_for_environmental_escape(now).await;
        let protected = self.safety.refresh_post_death_protection(snapshot);
        let owner = confirmed_death_risk_owner(&snapshot.state);
        let mut encounter = assess(
            snapshot,
            |entry, position| self.safety.death_risks.matches(owner, entry, position, now),
            protected,
        );
        encounter.decision = if risk == GroundEffectRisk::Intersects {
            "flee"
        } else {
            "hold"
        };
        encounter.reason = if risk == GroundEffectRisk::Intersects {
            "hostile_ground_effect"
        } else {
            "ground_effect_unconfirmed"
        };
        encounter.escape_routes.clear();
        self.publish_environmental_encounter(encounter, now);
        let can_escape = ground_control
            && risk == GroundEffectRisk::Intersects
            && self.state.mission.permissions.contains(PermissionSet::MOVE)
            && self
                .movement_controller
                .as_ref()
                .is_some_and(|controller| controller.has_navigation_data());
        // Entering a verified crossing must not cancel its own movement.
        // The next departure still checks the current route and damage.
        let crossing = self.pending_movement.as_ref().is_some_and(|m| {
            m.purpose == MovementPurpose::Escape
                && m.hazard_crossing_revision.is_some()
                && m.hazard_crossing_revision
                    == self
                        .movement_controller
                        .as_ref()
                        .and_then(|c| c.installed_route_revision())
        });
        if can_escape
            && (owned_escape || crossing)
            && self.pending_movement.as_ref().is_some_and(|movement| {
                position.is_some_and(|from| from.map == movement.destination.map)
                    && effects.position_risk(movement.destination)
                        == GroundEffectRisk::ClearOfObserved
            })
        {
            self.protect_moving_escape(snapshot).await;
            // The existing grounded route/step checks validate the remaining
            // path against live hazard evidence. Do not restart it each tick.
            return Some(true);
        }
        if self.pending_movement.is_some()
            && !self
                .relinquish_environmental_movement(
                    ground_control,
                    "environmental safety took control",
                )
                .await
        {
            return Some(false);
        }
        if !can_escape {
            self.waiting(
                "environmental escape is waiting for confirmed grounded safety and navigation"
                    .into(),
            );
            return Some(true);
        }
        if let Some(running) = self.service_owned_stop().await {
            return Some(running);
        }
        let Some(position) = position else {
            return Some(true);
        };
        let candidates = environmental_escape_candidates(
            position,
            &effects,
            &self.safety.encounter.escape_danger,
        )
        .into_iter()
        .filter(|&point| {
            !self
                .safety
                .escape_failures
                .blocked(WorldPosition { point, ..position }, now)
        })
        .collect::<Vec<_>>();
        if candidates.is_empty() {
            self.waiting("no verified environmental escape destination available".into());
            return Some(true);
        }
        self.safety.encounter.escape_routes.clone_from(&candidates);
        if self.safety_route(MovementPurpose::Escape, candidates, 0.75) {
            self.safety.environmental_escape.movement =
                self.pending_movement.as_ref().map(|m| m.runtime.id);
        }
        Some(true)
    }

    pub(super) async fn tick_safety(&mut self, snapshot: &Snapshot) -> Option<bool> {
        let now = Instant::now();
        let protected = self.safety.refresh_post_death_protection(snapshot);
        let player = confirmed_death_risk_owner(&snapshot.state);
        // Combat escape is governed by current danger, never mission direction.
        // The interrupted quest is replanned after recovery by the normal scheduler.
        let mut encounter = assess(
            snapshot,
            |entry, position| {
                self.safety
                    .death_risks
                    .matches(player, entry, position, now)
            },
            protected,
        );
        if let Some(position) = snapshot
            .state
            .control
            .active_position(snapshot.state.position.player)
        {
            encounter.escape_routes.retain(|&point| {
                !self
                    .safety
                    .escape_failures
                    .blocked(WorldPosition { point, ..position }, now)
            });
        }
        if self.observed_group_mission()
            && encounter.player == 0
            && encounter.companions == 0
            && !protected
            && !encounter.attackers.is_empty()
        {
            // Normal party pressure belongs to group pacing, not the solo
            // escape/Recovery path. Direct attacks still preempt group work.
            encounter.decision = "continue";
            encounter.reason = "group_pressure";
        }
        let can_plan_escape = self
            .movement_controller
            .as_ref()
            .is_some_and(|controller| controller.has_navigation_data());
        let active = self.pending_movement.as_ref().map(|m| m.purpose);
        let target = encounter.attackers.first().map(|e| e.id);
        let escaping = active == Some(MovementPurpose::Escape);
        let mode = if target.is_none() && protected {
            "recover"
        } else if !escaping
            && encounter.decision == "flee"
            && encounter.player > 0
            && (encounter.escape_routes.is_empty() || !can_plan_escape)
        {
            "defend_no_exit"
        } else if target.is_some()
            && (encounter.decision == "flee"
                || protected
                || (escaping && !encounter.can_end_escape_with_attackers(snapshot)))
        {
            "flee"
        } else {
            encounter.decision
        };
        let event = (mode, target, encounter.player, encounter.companions);
        let confirmed_ended = target.is_none()
            && player
                .and_then(|owner| snapshot.state.entities.0.get(&owner))
                .and_then(|entity| entity.in_combat())
                == Some(false);
        self.safety.caster_engagement.observe(confirmed_ended);
        if confirmed_ended {
            self.safety.escape_pet_recall = EscapePetRecall::default();
            self.safety.escape_failures = EscapeFailures::default();
        }

        let tactical = active == Some(MovementPurpose::TacticalReposition);
        let keep_tactical = tactical && self.tactical_still_viable(snapshot, &encounter, now);
        self.safety.encounter = encounter;
        self.safety.mode = mode;
        self.safety.last_assessed = Some(now);
        if self.safety.last_event != Some(event) {
            self.safety.last_event = Some(event);
            self.diagnostic(
                DiagnosticStream::Transition,
                "combat_survival_decision",
                self.safety.status(),
            );
        }
        if keep_tactical {
            return Some(true);
        }
        if tactical
            && !self
                .stop_active_movement_for_handoff("tactical reposition yielded to defense")
                .await
                .driver_alive()
        {
            return Some(false);
        }
        self.safety.caster_engagement.active = None;
        if mode == "flee" && escaping {
            let redirect = snapshot
                .state
                .control
                .active_position(snapshot.state.position.player)
                .zip(self.pending_movement.as_ref())
                .is_some_and(|(from, m)| {
                    self.safety
                        .encounter
                        .redirect(from.point, m.destination.point)
                });
            if !redirect {
                return Some(true);
            }
            self.diagnostic(
                DiagnosticStream::Transition,
                "combat_escape_redirect",
                self.safety.status(),
            );
        }
        if escaping
            || active == Some(MovementPurpose::CorpseRun)
            || matches!(mode, "flee" | "recover") && active.is_some()
        {
            if mode == "flee"
                && self.safety.encounter.player > 0
                && let Some(player) = self.active_mover_position()
            {
                self.defer_interrupted_turn_in_search(player);
            }
            if !self
                .stop_active_movement_for_handoff("survival state changed")
                .await
                .driver_alive()
            {
                return Some(false);
            }
        }
        match mode {
            "flee" => {
                self.pending_quest_action = None;
                self.finish_pending_facing("cancelled", "escape");
                if let Some(running) = self.service_owned_stop().await {
                    if !running {
                        return Some(false);
                    }
                    // No safe new ground route yet. Keep existing direct
                    // nonmovement defense available, without arming a cooldown.
                    return (self.safety.encounter.player == 0).then_some(true);
                }
                let routes = self.safety.encounter.escape_routes.clone();
                if routes.is_empty() || !can_plan_escape {
                    self.waiting("no safer escape route available".into());
                    return (self.safety.encounter.player == 0).then_some(true);
                }
                if self.safety_route(MovementPurpose::Escape, routes, 3.) {
                    Some(true)
                } else {
                    (self.safety.encounter.player == 0).then_some(true)
                }
            }
            "recover" => {
                // No recovery action available: yield to other safe scheduler work.
                self.service_protected_player_recovery(snapshot, now).await
            }
            "hold" => Some(true),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ground_effect_engine(with_navigation: bool) -> (LaneEngine, mpsc::Receiver<WorkerToProxy>) {
        use wow_state::{
            entities::{EntityKind, EntityState},
            ground_effects::GroundEffectObservation,
        };
        let player = EntityId(1);
        let caster = EntityId(7);
        let effect = EntityId(8);
        let start = WorldPosition {
            map: 1,
            ..Default::default()
        };
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.position.player = Some(start);
        state.transport.attached = Some(false);
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                position: Some(start),
                health: Some((100, 100)),
                level: Some(10),
                power_type: Some(0),
                power: Some((100, 100)),
                ..Default::default()
            },
        );
        // The hostile caster is visible but not attacking the player (or pet).
        state.entities.0.insert(
            caster,
            EntityState {
                id: caster,
                kind: EntityKind::Unit,
                position: Some(WorldPosition {
                    point: Vec3::new(50., 0., 0.),
                    ..start
                }),
                hostile: true,
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            effect,
            EntityState {
                id: effect,
                position: Some(start),
                ground_effect: Some(Box::new(GroundEffectObservation {
                    caster,
                    spell_id: 5740,
                    position: start,
                    radius_yards: 5.,
                    damage: None,
                    ticks: None,
                    server_cast_time_ms: None,
                    observed_at_ms: Millis::wall_clock_now().0,
                    expires_at_ms: None,
                })),
                ..Default::default()
            },
        );
        let (mut engine, messages) =
            super::super::tests::test_engine(Mission::quest(MissionId(1)), state);
        if with_navigation {
            // These tests validate the route lease, not simulated ground
            // traversal. Actual path/step safety is the existing controller.
            let directory = std::env::temp_dir();
            let terrain = wow_navigation::TerrainSampler::new(&directory).unwrap();
            engine.movement_controller = Some(
                wow_navigation::MovementController::new_with_mmaps(terrain, &directory).unwrap(),
            );
        }
        (engine, messages)
    }

    fn queue_voluntary_route(engine: &mut LaneEngine) -> MovementId {
        let destination = WorldPosition {
            map: 1,
            point: Vec3::new(40., 0., 0.),
            orientation: 0.,
        };
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 1,
            objective: 0,
            destination,
        });
        engine.queue_world_movement(
            destination,
            1.,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );
        engine.pending_movement.as_ref().unwrap().runtime.id
    }

    fn direct_fire_engine(with_navigation: bool) -> (LaneEngine, mpsc::Receiver<WorkerToProxy>) {
        let (mut engine, output) = ground_effect_engine(with_navigation);
        engine.state.authoritative.entities.0.remove(&EntityId(7));
        engine.state.authoritative.entities.0.remove(&EntityId(8));
        engine.state.authoritative.session.world_entry_revision = Some(StateRevision(1));
        engine.state.authoritative.position.provenance = MovementProvenance::Server;
        (engine, output)
    }

    fn fire_damage() -> EnvironmentalDamage {
        EnvironmentalDamage {
            victim: EntityId(1),
            kind: EnvironmentalDamageKind::Fire,
            amount: 12,
            absorbed: 2,
            resisted: 3,
            map: 1,
            observed_at_ms: Millis::wall_clock_now().0,
        }
    }

    fn observe_damage(engine: &mut LaneEngine, damage: EnvironmentalDamage) -> bool {
        let delta = wow_state::reduce(
            &mut engine.state.authoritative,
            ProtocolObservation::EnvironmentalDamage(damage),
        );
        delta
            .changed
            .iter()
            .any(|changed| changed == "environmental_damage")
            && engine.observe_environmental_damage()
    }

    #[tokio::test]
    async fn direct_environmental_fire_uses_checked_departure_and_exact_stop_fence() {
        let (mut engine, mut output) = direct_fire_engine(true);
        let original = queue_voluntary_route(&mut engine);
        let damage = fire_damage();
        assert!(observe_damage(&mut engine, damage));
        assert_eq!(
            engine.background_wake(PlayerLifeStatus::Alive, None, true, false),
            Some(BackgroundWake::Environment)
        );
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(
            observed_hostile_ground_effects(&snapshot, Millis::wall_clock_now().0)
                .areas
                .is_empty()
        );
        assert_eq!(
            snapshot.state.entities.0[&EntityId(1)].health,
            Some((100, 100))
        );
        assert!(
            engine
                .tick_environmental_safety(&snapshot)
                .await
                .unwrap_or(true)
        );
        assert!(engine.pending_movement.is_none());
        let WorkerToProxy::Action(stop) = output.try_recv().expect("owned stop") else {
            panic!("expected stop");
        };
        assert_eq!(stop.command(), &GameplayCommand::StopMovement);
        // No move until the exact owned-stop evidence arrives.
        assert!(engine.pending_owned_stop.is_some());
        assert!(
            engine
                .tick_environmental_safety(&snapshot)
                .await
                .unwrap_or(true)
        );
        assert!(engine.pending_movement.is_none());
        super::super::tests::settle_test_owned_stop(&mut engine, &stop).await;
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(
            engine.tick_environmental_safety(&snapshot).await,
            Some(true)
        );
        let movement = engine
            .pending_movement
            .as_ref()
            .expect("candidate route lease");
        let id = movement.runtime.id;
        assert_ne!(id, original);
        assert_eq!(movement.purpose, MovementPurpose::Escape);
        assert!(engine.owns_environmental_escape(movement));
        assert!(!engine.owns_mapped_environmental_escape(movement));
        assert_eq!(engine.safety.encounter.reason, "environmental_fire_damage");
        assert_eq!(engine.safety.encounter.escape_routes.len(), 16);
        assert!(engine.safety.encounter.escape_routes.iter().all(|p| {
            (p.distance(snapshot.state.position.player.unwrap().point) - 8.).abs() < 0.001
        }));
        while let Ok(message) = output.try_recv() {
            if let WorkerToProxy::Action(action) = message {
                assert_eq!(action.command(), &GameplayCommand::StopMovement);
            }
        }
        assert!(!observe_damage(
            &mut engine,
            EnvironmentalDamage {
                observed_at_ms: damage.observed_at_ms + 1,
                ..damage
            }
        ));
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(
            engine.tick_environmental_safety(&snapshot).await,
            Some(true)
        );
        assert_eq!(engine.pending_movement.as_ref().unwrap().runtime.id, id);
        // New hostile evidence refreshes the actual route-safety input; it
        // neither falsely declares the fire gone nor creates another lease.
        let danger = Vec3::new(3., 0., 0.);
        engine.state.authoritative.entities.0.insert(
            EntityId(55),
            wow_state::entities::EntityState {
                id: EntityId(55),
                kind: wow_state::entities::EntityKind::Unit,
                position: Some(WorldPosition {
                    point: danger,
                    ..snapshot.state.position.player.unwrap()
                }),
                hostile: true,
                health: Some((100, 100)),
                target: Some(EntityId(1)),
                ..Default::default()
            },
        );
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(
            engine.tick_environmental_safety(&snapshot).await,
            Some(true)
        );
        assert!(engine.safety.encounter.escape_danger.contains(&danger));
        assert_eq!(engine.pending_movement.as_ref().unwrap().runtime.id, id);
        // A terminal route outcome consumes the single attempt. The old
        // log remains diagnostic evidence only; it cannot create a new lease.
        engine.pending_movement = None;
        assert_eq!(engine.tick_environmental_safety(&snapshot).await, None);
        assert_eq!(engine.tick_environmental_safety(&snapshot).await, None);
        assert!(!engine.safety.environmental_escape.confirmed());
        assert!(engine.pending_movement.is_none());
        assert!(observe_damage(
            &mut engine,
            EnvironmentalDamage {
                observed_at_ms: damage.observed_at_ms + 2,
                ..damage
            }
        ));
    }

    #[tokio::test]
    async fn environmental_fire_observation_wakes_the_normal_mission_scheduler() {
        let (mut engine, mut output) = direct_fire_engine(true);
        let original = queue_voluntary_route(&mut engine);
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::EnvironmentalDamage(fire_damage())
                ))
                .await
        );
        assert!(
            engine
                .state
                .authoritative
                .last_environmental_damage
                .is_some()
        );
        assert!(engine.direct_fire_escape_pending());
        assert!(engine.pending_movement.is_none());
        let WorkerToProxy::Action(stop) = output.try_recv().expect("woke existing stop handoff")
        else {
            panic!("expected stop");
        };
        super::super::tests::settle_test_owned_stop(&mut engine, &stop).await;
        assert!(engine.tick_mission().await);
        let movement = engine
            .pending_movement
            .as_ref()
            .expect("owned departure candidate");
        assert_ne!(movement.runtime.id, original);
        assert!(engine.owns_environmental_escape(movement));
        assert!(!engine.owns_mapped_environmental_escape(movement));
    }

    #[tokio::test]
    async fn mapped_area_supersedes_damage_only_fire_attempt() {
        let (mut engine, mut output) = direct_fire_engine(true);
        assert!(observe_damage(&mut engine, fire_damage()));
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(
            engine.tick_environmental_safety(&snapshot).await,
            Some(true)
        );
        let before = engine.pending_movement.as_ref().unwrap().runtime.id;
        let (mapped, _) = ground_effect_engine(true);
        for source in [EntityId(7), EntityId(8)] {
            engine.state.authoritative.entities.0.insert(
                source,
                mapped.state.authoritative.entities.0[&source].clone(),
            );
        }
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(
            engine.tick_environmental_safety(&snapshot).await,
            Some(true)
        );
        assert!(engine.pending_movement.is_none());
        assert!(engine.safety.environmental_escape.direct_fire.is_none());
        let WorkerToProxy::Action(stop) = output.try_recv().expect("mapped hazard handoff stop")
        else {
            panic!("expected stop");
        };
        super::super::tests::settle_test_owned_stop(&mut engine, &stop).await;
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(
            engine.tick_environmental_safety(&snapshot).await,
            Some(true)
        );
        let movement = engine.pending_movement.as_ref().unwrap();
        assert_ne!(movement.runtime.id, before);
        assert!(engine.owns_mapped_environmental_escape(movement));
        assert_eq!(engine.safety.encounter.reason, "hostile_ground_effect");
    }

    #[tokio::test]
    async fn direct_environmental_fire_ignores_nonharmful_other_or_manual_evidence() {
        let (mut engine, mut output) = direct_fire_engine(true);
        let damage = fire_damage();
        // A nearby game object with no typed damage or hostile area
        // observation is not sufficient evidence of a harmful fire.
        engine.state.authoritative.entities.0.insert(
            EntityId(44),
            wow_state::entities::EntityState {
                id: EntityId(44),
                kind: wow_state::entities::EntityKind::GameObject,
                position: engine.state.authoritative.position.player,
                ..Default::default()
            },
        );
        for rejected in [
            EnvironmentalDamage {
                victim: EntityId(99),
                ..damage
            },
            EnvironmentalDamage { map: 2, ..damage },
            EnvironmentalDamage {
                amount: 0,
                absorbed: 12,
                ..damage
            },
            EnvironmentalDamage {
                kind: EnvironmentalDamageKind::Fall,
                ..damage
            },
            EnvironmentalDamage {
                kind: EnvironmentalDamageKind::Drowning,
                ..damage
            },
            EnvironmentalDamage {
                kind: EnvironmentalDamageKind::Slime,
                ..damage
            },
            EnvironmentalDamage {
                kind: EnvironmentalDamageKind::Lava,
                ..damage
            },
            EnvironmentalDamage {
                kind: EnvironmentalDamageKind::Exhausted,
                ..damage
            },
        ] {
            assert!(!observe_damage(&mut engine, rejected));
        }
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_environmental_safety(&snapshot).await, None);
        assert!(engine.pending_movement.is_none());
        assert!(output.try_recv().is_err());
        assert!(observe_damage(&mut engine, damage));
        assert!(
            engine
                .handle(LaneMessage::SetPause(PauseReasons::PLAYER_CONTROL))
                .await
        );
        assert!(!engine.safety.environmental_escape.confirmed());
        assert!(!observe_damage(&mut engine, damage));
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_environmental_safety(&snapshot).await, None);
        assert!(engine.pending_movement.is_none());
        assert!(output.try_recv().is_err());
    }

    #[tokio::test]
    async fn environmental_fire_exhausted_candidates_defer_without_stopping_valid_work() {
        let (mut engine, mut output) = direct_fire_engine(true);
        let route = queue_voluntary_route(&mut engine);
        let origin = engine.state.authoritative.position.player.unwrap();
        // Existing route failure evidence, not a guessed hazard area.
        for point in ring(origin.point, 8.) {
            engine
                .safety
                .escape_failures
                .record(WorldPosition { point, ..origin }, Instant::now());
        }
        assert!(observe_damage(&mut engine, fire_damage()));
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_environmental_safety(&snapshot).await, None);
        assert_eq!(engine.tick_environmental_safety(&snapshot).await, None);
        assert_eq!(engine.pending_movement.as_ref().unwrap().runtime.id, route);
        assert!(!engine.safety.environmental_escape.confirmed());
        assert!(output.try_recv().is_err());
    }

    #[tokio::test]
    async fn direct_environmental_fire_yields_when_no_grounded_navigation_or_owner() {
        for scenario in 0..6 {
            let (mut engine, mut output) = direct_fire_engine(scenario != 0);
            assert!(observe_damage(&mut engine, fire_damage()));
            match scenario {
                1 => engine.state.authoritative.control.mover = Some(EntityId(33)),
                2 => engine.state.authoritative.transport.attached = Some(true),
                3 => engine.state.ownership = engine.state.ownership.next(),
                4 => engine.state.mission.permissions.remove(PermissionSet::MOVE),
                5 => engine.state.authoritative.position.flags = 0x0000_1000,
                _ => {}
            }
            let snapshot = Snapshot::from_state(&engine.state.authoritative);
            assert_eq!(engine.tick_environmental_safety(&snapshot).await, None);
            assert!(engine.pending_movement.is_none());
            assert!(!engine.safety.environmental_escape.confirmed());
            assert!(output.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn hostile_ground_effect_without_attacker_preempts_and_reuses_escape_lease() {
        let (mut engine, mut output) = ground_effect_engine(true);
        let original = queue_voluntary_route(&mut engine);
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(wow_policy::combat::engagement::attackers(&snapshot).is_empty());
        assert_eq!(
            engine.tick_environmental_safety(&snapshot).await,
            Some(true)
        );
        assert!(
            engine.pending_movement.is_none(),
            "no escape motion while stop is unresolved"
        );
        let WorkerToProxy::Action(stop) = output.try_recv().expect("actual preemption stop") else {
            panic!("expected stop");
        };
        super::super::tests::settle_test_owned_stop(&mut engine, &stop).await;
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(
            engine.tick_environmental_safety(&snapshot).await,
            Some(true)
        );
        let escape = engine.pending_movement.as_ref().unwrap();
        let escape_id = escape.runtime.id;
        assert_ne!(escape_id, original);
        assert_eq!(escape.purpose, MovementPurpose::Escape);
        assert!(engine.owns_environmental_escape(escape));
        let effects = observed_hostile_ground_effects(&snapshot, Millis::wall_clock_now().0);
        assert_eq!(
            effects.position_risk(escape.destination),
            GroundEffectRisk::ClearOfObserved
        );
        assert!(effects.route_exits_danger(
            snapshot.state.position.player.unwrap(),
            &[escape.destination.point]
        ));
        assert_eq!(engine.safety.encounter.reason, "hostile_ground_effect");
        // No movement is emitted before the ordinary route planner/step
        // validation; only the previously owned route may be stopped.
        while let Ok(message) = output.try_recv() {
            if let WorkerToProxy::Action(action) = message {
                assert_eq!(action.command(), &GameplayCommand::StopMovement);
            }
        }
        assert_eq!(
            engine.tick_environmental_safety(&snapshot).await,
            Some(true)
        );
        assert_eq!(
            engine.pending_movement.as_ref().unwrap().runtime.id,
            escape_id
        );
        // Exact authoritative disappearance releases only this escape lease.
        engine.state.authoritative.entities.0.remove(&EntityId(8));
        let cleared = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_environmental_safety(&cleared).await, None);
        assert!(engine.pending_movement.is_none());
        assert!(!engine.safety.environmental_escape.confirmed());
    }

    #[tokio::test]
    async fn unclassified_ground_effect_does_not_preempt_but_missing_evidence_holds_established_escape()
     {
        let (mut engine, mut output) = ground_effect_engine(true);
        let existing = queue_voluntary_route(&mut engine);
        let caster = engine
            .state
            .authoritative
            .entities
            .0
            .remove(&EntityId(7))
            .unwrap();
        let unknown = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_environmental_safety(&unknown).await, None);
        assert_eq!(
            engine.pending_movement.as_ref().unwrap().runtime.id,
            existing
        );
        assert!(output.try_recv().is_err());
        engine
            .state
            .authoritative
            .entities
            .0
            .insert(caster.id, caster);
        let exposed = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_environmental_safety(&exposed).await, Some(true));
        assert!(engine.pending_movement.is_none());
        let WorkerToProxy::Action(stop) = output.try_recv().expect("actual preemption stop") else {
            panic!("expected stop")
        };
        super::super::tests::settle_test_owned_stop(&mut engine, &stop).await;
        let exposed = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_environmental_safety(&exposed).await, Some(true));
        assert!(engine.owns_environmental_escape(engine.pending_movement.as_ref().unwrap()));
        engine.state.authoritative.entities.0.remove(&EntityId(7));
        let unknown_again = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(
            engine.tick_environmental_safety(&unknown_again).await,
            Some(true)
        );
        assert!(engine.safety.environmental_escape.confirmed());
        assert!(
            engine.pending_movement.is_none(),
            "cannot continue a stale escape route without hazard evidence"
        );
        engine.state.authoritative.entities.0.remove(&EntityId(8));
        let cleared = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_environmental_safety(&cleared).await, None);
        assert!(!engine.safety.environmental_escape.confirmed());
    }

    #[tokio::test]
    async fn unknown_replacement_cannot_inherit_removed_or_changed_exposure_source() {
        for reuse_guid in [false, true] {
            let (mut engine, mut output) = ground_effect_engine(true);
            let exposed = Snapshot::from_state(&engine.state.authoritative);
            assert_eq!(engine.tick_environmental_safety(&exposed).await, Some(true));
            assert!(engine.owns_environmental_escape(engine.pending_movement.as_ref().unwrap()));
            let mut unrelated = engine
                .state
                .authoritative
                .entities
                .0
                .remove(&EntityId(8))
                .unwrap();
            unrelated.id = if reuse_guid { EntityId(8) } else { EntityId(9) };
            // A different caster makes this replacement unclassified, even
            // if the dynamic object's GUID was reused and geometry is equal.
            unrelated.ground_effect.as_mut().unwrap().caster = EntityId(99);
            engine
                .state
                .authoritative
                .entities
                .0
                .insert(unrelated.id, unrelated);
            let replacement = Snapshot::from_state(&engine.state.authoritative);
            let effects = observed_hostile_ground_effects(&replacement, Millis::wall_clock_now().0);
            assert_eq!(
                effects.position_risk(replacement.state.position.player.unwrap()),
                GroundEffectRisk::Unknown
            );
            assert_eq!(engine.tick_environmental_safety(&replacement).await, None);
            let WorkerToProxy::Action(stop) =
                output.try_recv().expect("actual obsolete escape stop")
            else {
                panic!("expected stop")
            };
            assert_eq!(stop.command(), &GameplayCommand::StopMovement);
            assert!(!engine.safety.environmental_escape.confirmed());
            assert!(engine.pending_movement.is_none());
            // Further ordinary work is no longer captured after exact stop proof.
            super::super::tests::settle_test_owned_stop(&mut engine, &stop).await;
            let work = queue_voluntary_route(&mut engine);
            assert_eq!(engine.tick_environmental_safety(&replacement).await, None);
            assert_eq!(engine.pending_movement.as_ref().unwrap().runtime.id, work);
        }
    }

    #[tokio::test]
    async fn old_visible_but_clear_source_cannot_inherit_unrelated_unknown() {
        let (mut engine, mut output) = ground_effect_engine(true);
        let exposed = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_environmental_safety(&exposed).await, Some(true));
        let outside = WorldPosition {
            point: Vec3::new(20., 0., 0.),
            ..exposed.state.position.player.unwrap()
        };
        engine.state.authoritative.position.player = Some(outside);
        let mut unrelated = engine
            .state
            .authoritative
            .entities
            .0
            .get(&EntityId(8))
            .unwrap()
            .clone();
        unrelated.id = EntityId(9);
        unrelated.position = Some(outside);
        let effect = unrelated.ground_effect.as_mut().unwrap();
        effect.position = outside;
        effect.caster = EntityId(99);
        engine
            .state
            .authoritative
            .entities
            .0
            .insert(unrelated.id, unrelated);
        let replacement = Snapshot::from_state(&engine.state.authoritative);
        let effects = observed_hostile_ground_effects(&replacement, Millis::wall_clock_now().0);
        assert_eq!(effects.position_risk(outside), GroundEffectRisk::Unknown);
        assert_eq!(engine.tick_environmental_safety(&replacement).await, None);
        assert!(
            matches!(output.try_recv(), Ok(WorkerToProxy::Action(a)) if a.command() == &GameplayCommand::StopMovement)
        );
        assert!(!engine.safety.environmental_escape.confirmed());
        assert!(engine.pending_movement.is_none());
    }

    #[tokio::test]
    async fn environmental_clear_releases_local_exposure_even_if_stop_driver_closed() {
        let (mut engine, output) = ground_effect_engine(true);
        let exposed = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_environmental_safety(&exposed).await, Some(true));
        drop(output);
        engine.state.authoritative.entities.0.remove(&EntityId(8));
        let cleared = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(
            engine.tick_environmental_safety(&cleared).await,
            Some(false)
        );
        assert!(!engine.safety.environmental_escape.confirmed());
        assert!(engine.pending_movement.is_none());
    }

    #[tokio::test]
    async fn environmental_fence_clears_only_matching_owned_movement_without_dispatch() {
        for replace_movement in [false, true] {
            let (mut engine, mut output) = ground_effect_engine(true);
            let exposed = Snapshot::from_state(&engine.state.authoritative);
            assert_eq!(engine.tick_environmental_safety(&exposed).await, Some(true));
            assert!(engine.owns_environmental_escape(engine.pending_movement.as_ref().unwrap()));
            let replacement = replace_movement.then(|| queue_voluntary_route(&mut engine));
            engine.clear_environmental_escape();
            assert_eq!(
                engine.pending_movement.as_ref().map(|m| m.runtime.id),
                replacement
            );
            assert!(!engine.safety.environmental_escape.confirmed());
            assert!(
                output.try_recv().is_err(),
                "fence revocation must not send a movement command"
            );
        }
    }

    #[tokio::test]
    async fn missing_pose_holds_only_an_exact_visible_source() {
        let (mut engine, _) = ground_effect_engine(true);
        let exposed = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_environmental_safety(&exposed).await, Some(true));
        engine.state.authoritative.position.player = None;
        let missing = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_environmental_safety(&missing).await, Some(true));
        assert!(engine.safety.environmental_escape.confirmed());
        engine.state.authoritative.entities.0.remove(&EntityId(8));
        let removed = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_environmental_safety(&removed).await, None);
        assert!(!engine.safety.environmental_escape.confirmed());
    }

    #[tokio::test]
    async fn large_confirmed_ground_effect_keeps_escape_candidates_bounded() {
        let (mut engine, _) = ground_effect_engine(true);
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(8))
            .unwrap()
            .ground_effect
            .as_mut()
            .unwrap()
            .radius_yards = 80.;
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        let start = snapshot.state.position.player.unwrap();
        let effects = observed_hostile_ground_effects(&snapshot, Millis::wall_clock_now().0);
        let candidates = environmental_escape_candidates(start, &effects, &[]);
        assert!(!candidates.is_empty());
        assert!(candidates.len() <= MAX_ESCAPE_FAILURES);
        assert!(
            candidates
                .iter()
                .all(|&candidate| effects.route_exits_danger(start, &[candidate]))
        );
    }

    #[tokio::test]
    async fn environmental_escape_without_nav_or_ground_control_holds_without_moving() {
        for with_navigation in [false, true] {
            let (mut engine, mut output) = ground_effect_engine(with_navigation);
            if with_navigation {
                // A controlled mover is not the confirmed grounded player.
                engine.state.authoritative.control.mover = Some(EntityId(33));
            }
            let snapshot = Snapshot::from_state(&engine.state.authoritative);
            assert_eq!(
                engine.tick_environmental_safety(&snapshot).await,
                Some(true)
            );
            assert!(engine.pending_movement.is_none());
            assert!(engine.safety.environmental_escape.confirmed());
            assert!(output.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn active_quest_destination_does_not_bias_combat_escape() {
        use wow_state::entities::{EntityKind, EntityState};
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(1);
        authoritative.position.player = Some(Default::default());
        authoritative.capabilities.class_id = Some(9);
        authoritative.entities.0.insert(
            EntityId(1),
            EntityState {
                level: Some(7),
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        for i in 2..7 {
            let id = EntityId(i);
            authoritative.entities.0.insert(
                id,
                EntityState {
                    id,
                    kind: EntityKind::Unit,
                    target: Some(EntityId(1)),
                    level: Some(7),
                    position: Some(WorldPosition {
                        point: Vec3::new(3., 0., 0.),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            );
        }
        let snapshot = Snapshot::from_state(&authoritative);
        let baseline = assess(&snapshot, |_, _| false, false);
        assert_eq!(baseline.decision, "flee");
        for y in [-85., 85.] {
            let (mut engine, _output) = super::super::tests::test_engine(
                Mission::quest(MissionId(1)),
                authoritative.clone(),
            );
            let destination = WorldPosition {
                point: Vec3::new(-80., y, 0.),
                ..Default::default()
            };
            let work = engine.set_work(QuestWorkKey::TravelToObjective {
                quest: 100,
                objective: 0,
                destination,
            });
            engine.queue_world_movement(
                destination,
                3.,
                None,
                PlanOrigin::SystemPolicy,
                work,
                MovementPurpose::SearchArea,
            );
            let _ = engine.tick_safety(&snapshot).await;
            assert_eq!(
                engine.safety.encounter.escape_routes,
                baseline.escape_routes
            );
            assert!(engine.safety.encounter.escape_routes[0].x < 0.);
            assert!(escape_route_is_safe(
                Vec3::default(),
                &engine.safety.encounter.escape_routes[..1],
                &engine.safety.encounter.escape_danger
            ));
        }
    }

    #[tokio::test]
    async fn active_escape_reassesses_new_opponents_and_yields_once_danger_clears() {
        use wow_state::entities::{EntityKind, EntityState};

        let player = EntityId(1);
        let start = WorldPosition {
            map: 1,
            ..Default::default()
        };
        let enemy = |id, x| EntityState {
            id: EntityId(id),
            kind: EntityKind::Unit,
            hostile: true,
            target: Some(player),
            unit_flags: Some(0x0008_0000),
            health: Some((100, 100)),
            level: Some(10),
            position: Some(WorldPosition {
                point: Vec3::new(x, 0., 0.),
                ..start
            }),
            ..Default::default()
        };
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(player.0);
        authoritative.position.player = Some(start);
        authoritative.capabilities.class_id = Some(3);
        authoritative.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                position: Some(start),
                health: Some((100, 100)),
                level: Some(10),
                power_type: Some(0),
                power: Some((90, 100)),
                ..Default::default()
            },
        );
        authoritative.entities.0.insert(EntityId(9), enemy(9, 5.));
        let (_, rx) = mpsc::channel(1);
        let (tx, mut output) = mpsc::channel(8);
        let mut engine = LaneEngine::new(
            LaneState {
                lane: LaneId(1),
                worker: WorkerGeneration(1),
                ownership: OwnershipGeneration::ZERO,
                movement_epoch: MovementEpoch::ZERO,
                mission: Mission::quest(MissionId(1)),
                mission_revision: MissionRevision::ZERO,
                permission_revision: PermissionRevision::ZERO,
                pause: PauseReasons::empty(),
                activation: ActivationStage::Act,
                authoritative,
                activity: crate::activity::ActivityArbiter::default(),
            },
            rx,
            tx,
        );
        let destination = WorldPosition {
            point: Vec3::new(-15., 0., 0.),
            ..start
        };
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 0,
            objective: 0,
            destination,
        });
        engine.queue_world_movement(
            destination,
            3.,
            None,
            PlanOrigin::Recovery,
            work,
            MovementPurpose::Escape,
        );
        // Missing resource evidence must not drop an existing escape lease.
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&player)
            .unwrap()
            .power = None;
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_safety(&snapshot).await, Some(true));
        assert!(engine.pending_movement.is_some());
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&player)
            .unwrap()
            .power = Some((90, 100));
        engine
            .state
            .authoritative
            .entities
            .0
            .insert(EntityId(10), enemy(10, 8.));
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_safety(&snapshot).await, Some(true));
        assert_eq!(engine.safety.encounter.attackers.len(), 2);
        assert!(engine.pending_movement.is_some());
        // The second creature switches away. The remaining observed opponent
        // warrants defense, not a continued retreat toward a now-stale goal.
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(10))
            .unwrap()
            .target = Some(EntityId(99));
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(engine.tick_safety(&snapshot).await.is_none());
        assert!(engine.pending_movement.is_none());
        assert_eq!(engine.safety.encounter.attackers.len(), 1);
        assert_eq!(engine.safety.encounter.decision, "continue");
        assert!(
            matches!(output.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &GameplayCommand::StopMovement)
        );
    }

    #[test]
    fn caster_reposition_attempt_is_not_rearmed_by_deadline_or_target_switch() {
        let now = Instant::now();
        let mut engagement = CasterEngagement::default();
        engagement.begin(EntityId(1), 686, now);
        assert_eq!(engagement.active, Some((EntityId(1), 686)));
        engagement.observe(false);
        assert!(engagement.tried, "absence of confirmed end does not rearm");
        engagement.observe(true);
        assert!(!engagement.tried, "confirmed combat end rearms");
    }

    #[test]
    fn death_risk_remains_scoped_until_replaced_or_capacity_evicted() {
        let mut risks = DeathRisks::default();
        let now = Instant::now();
        let owner = EntityId(1);
        let position = WorldPosition {
            map: 1,
            ..Default::default()
        };
        risks.record(owner, 587, position, 1);
        let shifted = WorldPosition {
            point: Vec3::new(20., 0., 0.),
            ..position
        };
        let repeated = now + Duration::from_secs(60);
        risks.record(owner, 587, shifted, 2);
        assert_eq!(risks.recent.len(), 1);
        assert_eq!(risks.recent[0].position, position);
        let active = now + Duration::from_secs(3600);
        assert!(risks.matches(Some(owner), 587, Some(position), active));
        assert!(!risks.matches(Some(EntityId(2)), 587, Some(position), active));
        assert!(!risks.matches(Some(owner), 588, Some(position), active));
        assert!(!risks.matches(Some(owner), 587, None, active));
        assert!(risks.matches(
            Some(owner),
            587,
            Some(position),
            repeated + Duration::from_secs(3600)
        ));
        for entry in 1..=MAX_DEATH_RISKS as u32 {
            risks.record(owner, entry, position, 3 + u64::from(entry));
        }
        assert_eq!(risks.recent.len(), MAX_DEATH_RISKS);
        assert!(!risks.matches(Some(owner), 587, Some(position), repeated));
    }

    #[test]
    fn corpse_route_unadmitted_attempts_do_not_consume_budget_or_create_a_wait() {
        let (mut engine, origin, corpse) = super::super::tests::graveyard_corpse_fixture();
        for _ in 0..7 {
            engine.route_to_corpse(EntityId(3177), origin, corpse);
            assert!(engine.pending_movement.is_none());
            assert_eq!(engine.safety.route.attempts, 0);
            assert!(engine.safety.last_corpse_route.is_none());
        }
    }

    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn corpse_route_keeps_distinct_current_failed_approach_witnesses_and_admitted_budget() {
        use wow_navigation::{MovementController, TerrainSampler};
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap();
        let (mut engine, origin, corpse) = super::super::tests::graveyard_corpse_fixture();
        let player = EntityId(3177);
        engine.movement_controller = Some(controller.clone());
        let context = wow_navigation::GroundPreviewContext {
            stamp: engine.state.stamp(),
            character: player.0,
        };
        let blocked = [
            Vec3::new(-6449.0825, 493.631_68, 386.312_56),
            Vec3::new(-6454.8525, 484.697_85, 386.0622),
        ];
        let cancelled = || false;
        for point in blocked {
            let plan = controller
                .plan_route_cancellable_with_straightness(origin, point, 0.7, &cancelled)
                .unwrap();
            let failure = controller
                .preview_ground_route_prefix(&plan, origin, 1.05, 3., false, &cancelled)
                .expect_err("actual captured candidate static blocked");
            assert!(failure.static_obstruction);
            let witness = controller
                .remember_ground_obstruction(context, origin, &failure)
                .expect("positive static witness");
            engine.record_failed_corpse_approach(
                context,
                origin,
                WorldPosition { point, ..origin },
                witness,
            );
            let length = engine.safety.corpse_approach_failures.len();
            engine.record_failed_corpse_approach(
                context,
                origin,
                WorldPosition { point, ..origin },
                witness,
            );
            assert_eq!(engine.safety.corpse_approach_failures.len(), length);
        }
        // A physical stop obligation without a queued command can settle only
        // on newer authoritative stationary evidence, never on a route retry.
        let handoff = MovementHandoff::capture(&engine.state, false);
        engine.arm_owned_stop(handoff, PlanOrigin::Recovery);
        assert!(engine.pending_owned_stop.is_some());
        engine.route_to_corpse(player, origin, corpse);
        assert!(engine.pending_movement.is_none());
        assert_eq!(engine.safety.route.attempts, 0);
        assert!(engine.pending_owned_stop.is_some());
        engine.state.authoritative.position.client_time += 1;
        engine.refresh_owned_stop();
        assert!(engine.pending_owned_stop.is_none());
        engine.route_to_corpse(player, origin, corpse);
        let admitted = engine
            .pending_movement
            .as_ref()
            .expect("other existing approach remains eligible");
        let candidates = std::iter::once(admitted.destination.point)
            .chain(admitted.alternate_destinations.iter().copied())
            .collect::<Vec<_>>();
        for failed in blocked {
            assert!(
                !candidates
                    .iter()
                    .any(|candidate| candidate.distance(failed) <= 0.05),
                "current exact distinct failed approach must remain deferred: {failed:?}"
            );
        }
        assert!(candidates.iter().any(|candidate| {
            candidate.distance(Vec3::new(-6448.7827, 515.212, 386.416_87)) <= 0.05
        }));
        assert_eq!(engine.safety.route.attempts, 1);
        let original_id = admitted.runtime.id;
        engine.route_to_corpse(player, origin, corpse);
        assert_eq!(
            engine.pending_movement.as_ref().unwrap().runtime.id,
            original_id
        );
        assert_eq!(engine.safety.route.attempts, 1);
        engine.pending_movement = None;
        engine.route_to_corpse(player, origin, corpse);
        assert!(
            engine.pending_movement.is_none(),
            "unchanged evidence cannot replay route admission"
        );
        assert_eq!(engine.safety.route.attempts, 1);

        // Capacity management only: reuse one real opaque segment to exercise
        // distinct metadata keys. These synthetic points are NOT route candidates
        // and this assertion makes no claim about their physical reachability.
        let (failed, witness) = engine.safety.corpse_approach_failures[0];
        engine.safety.corpse_approach_failures.clear();
        for index in 0..=MAX_CORPSE_APPROACH_FAILURES {
            engine.record_failed_corpse_approach(
                context,
                origin,
                WorldPosition {
                    point: Vec3::new(index as f32, 0., 0.),
                    ..failed.destination
                },
                witness,
            );
        }
        assert_eq!(
            engine.safety.corpse_approach_failures.len(),
            MAX_CORPSE_APPROACH_FAILURES
        );
        let changed_origin = WorldPosition {
            point: Vec3::new(origin.point.x + 1., origin.point.y, origin.point.z),
            ..origin
        };
        engine.record_failed_corpse_approach(context, changed_origin, failed.destination, witness);
        assert_eq!(engine.safety.corpse_approach_failures.len(), 1);
        let foreign = wow_navigation::GroundPreviewContext {
            character: context.character + 1,
            ..context
        };
        engine.record_failed_corpse_approach(foreign, origin, failed.destination, witness);
        assert_eq!(engine.safety.corpse_approach_failures.len(), 1);
        assert_eq!(
            engine.safety.corpse_approach_failures[0]
                .0
                .context
                .character,
            foreign.character
        );
    }

    #[test]
    fn corpse_approach_failure_is_exact_scoped_and_does_not_cover_other_targets() {
        let context = wow_navigation::GroundPreviewContext {
            stamp: ValidityStamp::default(),
            character: 3177,
        };
        let origin = WorldPosition {
            map: 0,
            point: Vec3::new(1., 2., 3.),
            orientation: 0.,
        };
        let corpse = WorldPosition {
            point: Vec3::new(20., 30., 4.),
            ..origin
        };
        let destination = WorldPosition {
            point: Vec3::new(21., 31., 4.),
            ..origin
        };
        let failed = CorpseApproachFailure {
            context,
            generation: 7,
            corpse,
            origin,
            destination,
        };
        let mut refreshed = context;
        refreshed.stamp.state = refreshed.stamp.state.next();
        assert!(failed.matches(refreshed, 7, corpse, origin));
        assert!(!failed.matches(context, 8, corpse, origin));
        assert!(!failed.matches(context, 7, WorldPosition { map: 1, ..corpse }, origin));
        assert!(!failed.matches(
            context,
            7,
            corpse,
            WorldPosition {
                point: Vec3::new(2., 2., 3.),
                ..origin
            },
        ));
        refreshed.stamp.ownership = refreshed.stamp.ownership.next();
        assert!(!failed.matches(refreshed, 7, corpse, origin));
        assert!(!failed.matches(
            wow_navigation::GroundPreviewContext {
                character: 3178,
                ..context
            },
            7,
            corpse,
            origin,
        ));
        assert_eq!(failed.destination, destination);
        assert_ne!(failed.destination, corpse);
    }

    #[test]
    fn failed_escape_exits_are_local_and_do_not_expire() {
        let mut failures = EscapeFailures::default();
        let now = Instant::now();
        let at = |map, x, z| WorldPosition {
            map,
            point: Vec3::new(x, 0., z),
            ..Default::default()
        };
        failures.record(at(1, 0., 0.), now);
        assert!(failures.blocked(at(1, 2., 4.), now));
        assert!(!failures.blocked(at(1, 5., 0.), now));
        assert!(!failures.blocked(at(2, 2., 0.), now));
        assert!(!failures.blocked(at(1, 2., 6.), now));
        assert!(failures.blocked(at(1, 0., 0.), now + Duration::from_secs(86400)));
        for i in 1..=MAX_ESCAPE_FAILURES {
            failures.record(at(1, i as f32 * 8., 0.), now);
        }
        assert_eq!(failures.0.len(), MAX_ESCAPE_FAILURES);
        assert!(!failures.blocked(at(1, 0., 0.), now));
    }

    #[test]
    fn unanswered_reclaims_tighten_radius_with_bounded_retries() {
        let mut safety = Safety::default();
        let now = Instant::now();
        for radius in [18., 10., 5.] {
            assert!(safety.retry_closer(now));
            assert_eq!(safety.reclaim_radius(), radius);
        }
        assert!(!safety.retry_closer(now));
        safety.reset_route();
        assert_eq!(safety.reclaim_radius(), 32.);
    }
    #[test]
    fn death_request_admission_requires_actual_send_and_never_retries_silence() {
        let mut safety = Safety::default();
        let now = Instant::now();
        for i in 0..12 {
            assert!(safety.release_due(now + Duration::from_secs(20 * i)));
            assert!(safety.query_due(now + Duration::from_secs(20 * i)));
        }
        safety.release.record_sent();
        safety.query.record_sent();
        assert!(!safety.release_due(now + Duration::from_secs(86400)));
        assert!(!safety.query_due(now + Duration::from_secs(86400)));
        assert!(safety.release_exhausted() && safety.query_exhausted());
    }

    #[test]
    fn resurrection_protection_requires_confirmed_recovered_resources() {
        let mut safety = Safety::default();
        safety.transition(PlayerLifeStatus::Alive, Some(PlayerLifeStatus::Ghost));
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(7);
        let player = EntityId(7);
        assert!(safety.refresh_post_death_protection(&Snapshot::from_state(&state)));
        state.entities.0.insert(
            player,
            wow_state::entities::EntityState {
                id: player,
                health: Some((100, 100)),
                power_type: Some(0),
                power: Some((1, 100)),
                ..Default::default()
            },
        );
        assert!(safety.refresh_post_death_protection(&Snapshot::from_state(&state)));
        state.entities.0.get_mut(&player).unwrap().power = Some((100, 100));
        assert!(!safety.refresh_post_death_protection(&Snapshot::from_state(&state)));
        assert!(!safety.post_death_protected());
    }

    #[test]
    fn release_waits_for_ghost_and_retries_are_bounded() {
        let mut s = Safety::default();
        let now = Instant::now();
        assert!(s.release_due(now));
        s.release.record_sent();
        assert!(!s.release_due(now + Duration::from_secs(90)));
        s.transition(PlayerLifeStatus::Ghost, Some(PlayerLifeStatus::Dead));
        assert!(s.settled(now));
        assert!(s.settled(now + Duration::from_secs(11)));
        s.transition(PlayerLifeStatus::Alive, Some(PlayerLifeStatus::Ghost));
        assert!(s.protection);
        s.transition(PlayerLifeStatus::Dead, Some(PlayerLifeStatus::Alive));
        assert!(s.release_due(Instant::now()));
    }
}
