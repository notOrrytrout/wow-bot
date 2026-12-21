use super::*;
use serde_json::{Value, json};
use wow_policy::combat::survival::{Encounter, assess, assess_toward, ring};

const ESCAPE_FAILURE_TTL: Duration = Duration::from_secs(15);
// The policy generates at most three 16-direction rings per attempt.
const MAX_ESCAPE_FAILURES: usize = 48;
const ESCAPE_FAILURE_RADIUS: f32 = 4.;

#[derive(Default)]
struct EscapeFailures(Vec<(WorldPosition, Instant)>);

impl EscapeFailures {
    fn blocked(&self, destination: WorldPosition, now: Instant) -> bool {
        self.0
            .iter()
            .any(|(failed, until)| now < *until && nearby_escape_exit(*failed, destination))
    }

    fn record(&mut self, destination: WorldPosition, now: Instant) {
        if !destination.point.is_finite() {
            return;
        }
        self.0.retain(|(old, until)| {
            now < *until && !(old.map == destination.map && old.point == destination.point)
        });
        if self.0.len() >= MAX_ESCAPE_FAILURES {
            self.0.remove(0);
        }
        self.0.push((destination, now + ESCAPE_FAILURE_TTL));
    }
}

fn nearby_escape_exit(a: WorldPosition, b: WorldPosition) -> bool {
    a.map == b.map
        && (a.point.x - b.point.x).hypot(a.point.y - b.point.y) <= ESCAPE_FAILURE_RADIUS
        && (a.point.z - b.point.z).abs() <= 5.
}

// Local, session-only avoidance evidence; never persisted or logged.
const DEATH_RISK_TTL: Duration = Duration::from_secs(5 * 60);
const MAX_DEATH_RISKS: usize = 32;
const DEATH_RISK_RADIUS: f32 = 24.;
const DEATH_RISK_FLOOR_YARDS: f32 = 8.;

struct DeathRisk {
    entry: u32,
    position: WorldPosition,
    expires: Instant,
}

impl DeathRisk {
    fn matches(&self, entry: u32, position: WorldPosition) -> bool {
        self.entry == entry
            && self.position.map == position.map
            && position.point.is_finite()
            && (self.position.point.x - position.point.x)
                .hypot(self.position.point.y - position.point.y)
                <= DEATH_RISK_RADIUS
            && (self.position.point.z - position.point.z).abs() <= DEATH_RISK_FLOOR_YARDS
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
    fn record(&mut self, owner: EntityId, entry: u32, position: WorldPosition, now: Instant) {
        if entry == 0 || !position.point.is_finite() {
            return;
        }
        if self.owner != Some(owner) {
            self.recent.clear();
            self.owner = Some(owner);
        }
        self.recent.retain(|risk| now < risk.expires);
        let position = if let Some(index) = self
            .recent
            .iter()
            .position(|risk| risk.matches(entry, position))
        {
            // Refresh a repeated death in this area without letting it drift.
            self.recent.remove(index).position
        } else {
            position
        };
        if self.recent.len() >= MAX_DEATH_RISKS {
            self.recent.remove(0);
        }
        self.recent.push(DeathRisk {
            entry,
            position,
            expires: now + DEATH_RISK_TTL,
        });
    }

    fn matches(
        &self,
        owner: Option<EntityId>,
        entry: u32,
        position: Option<WorldPosition>,
        now: Instant,
    ) -> bool {
        owner.is_some()
            && self.owner == owner
            && position.is_some_and(|position| {
                self.recent
                    .iter()
                    .any(|risk| now < risk.expires && risk.matches(entry, position))
            })
    }
}

const TACTICAL_REPOSITION_BUDGET: Duration = Duration::from_secs(2);
const TACTICAL_ENCOUNTER_QUIET: Duration = Duration::from_secs(5);

#[derive(Default)]
struct CasterEngagement {
    tried: bool,
    quiet_since: Option<Instant>,
    active: Option<(EntityId, u32, Instant)>,
}

impl CasterEngagement {
    fn observe(&mut self, engaged: bool, now: Instant) {
        if engaged {
            if self.quiet_since.take().is_some_and(|since| {
                now.saturating_duration_since(since) >= TACTICAL_ENCOUNTER_QUIET
            }) {
                self.tried = false;
            }
        } else {
            self.quiet_since.get_or_insert(now);
        }
    }

    fn begin(&mut self, target: EntityId, spell: u32, now: Instant) {
        self.tried = true;
        self.active = Some((target, spell, now + TACTICAL_REPOSITION_BUDGET));
    }
}

#[derive(Default)]
struct EscapePetRecall {
    attempted: bool,
    first_step: Option<(MovementId, WorldPosition, StateRevision)>,
}

#[derive(Default)]
pub(super) struct Safety {
    pub(super) encounter: Encounter,
    pub(super) corpse_target: Option<WorldPosition>,
    release: Retry,
    self_resurrection_until: Option<Instant>,
    query: Retry,
    route: Retry,
    reclaim_stage: usize,
    reclaim_after: Option<Instant>,
    ghost_since: Option<Instant>,
    protection: Option<Instant>,
    escape_retry: Option<Instant>,
    escape_failures: EscapeFailures,
    escape_travel_goal: Option<(MissionRevision, WorldPosition)>,
    escape_pet_recall: EscapePetRecall,
    death_risks: DeathRisks,
    caster_engagement: CasterEngagement,
    mode: &'static str,
    last_assessed: Option<Instant>,
    last_event: Option<(&'static str, Option<EntityId>, usize, usize)>,
}

#[derive(Default)]
struct Retry {
    attempts: usize,
    next: Option<Instant>,
}
impl Retry {
    fn due(&mut self, now: Instant, seconds: &[u64]) -> bool {
        if self.next.is_some_and(|deadline| now < deadline) {
            return false;
        }
        let Some(&delay) = seconds.get(self.attempts) else {
            return false;
        };
        self.next = Some(now + Duration::from_secs(delay));
        self.attempts += 1;
        true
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
        let mut death_risks = std::mem::take(&mut self.death_risks);
        let now = Instant::now();
        death_risks.recent.retain(|risk| now < risk.expires);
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
        now: Instant,
    ) -> usize {
        let owner = confirmed_death_risk_owner(state);
        if owner.is_none() || self.death_risks.owner != owner {
            return 0;
        }
        self.death_risks
            .recent
            .iter()
            .filter(|risk| now < risk.expires)
            .count()
    }

    pub(super) fn record_death(&mut self, state: &wow_state::AuthoritativeState) {
        let Some((player, at)) = confirmed_death_risk_owner(state).zip(state.position.player)
        else {
            return;
        };
        let now = Instant::now();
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
                self.death_risks.record(player, enemy.entry, position, now);
            }
        }
    }

    pub(super) fn transition(
        &mut self,
        status: PlayerLifeStatus,
        previous: Option<PlayerLifeStatus>,
    ) {
        let now = Instant::now();
        match status {
            PlayerLifeStatus::Dead | PlayerLifeStatus::Ghost => {
                if !previous.is_some_and(PlayerLifeStatus::requires_recovery) {
                    self.encounter = Encounter::default();
                    self.last_assessed = None;
                    self.escape_failures = EscapeFailures::default();
                    self.escape_travel_goal = None;
                    self.escape_pet_recall = EscapePetRecall::default();
                    self.caster_engagement = CasterEngagement::default();
                    self.release = Retry::default();
                    self.self_resurrection_until = None;
                    self.query = Retry::default();
                    self.reset_route();
                    self.mode = "death_recovery";
                    self.protection = None;
                }
                if status == PlayerLifeStatus::Ghost {
                    self.ghost_since = Some(now);
                }
            }
            PlayerLifeStatus::Alive
                if previous.is_some_and(PlayerLifeStatus::requires_recovery) =>
            {
                self.protection = Some(now + Duration::from_secs(60));
                self.ghost_since = None;
                self.mode = "recover";
                self.reset_route();
            }
            _ => {}
        }
    }
    pub(super) fn reset_route(&mut self) {
        self.corpse_target = None;
        self.route = Retry::default();
        self.reclaim_stage = 0;
        self.reclaim_after = None;
    }
    fn reclaim_radius(&self) -> f32 {
        [32., 18., 10., 5.][self.reclaim_stage]
    }
    pub(super) fn retry_closer(&mut self, now: Instant) -> bool {
        if self.reclaim_radius() <= 5. {
            return false;
        }
        self.reclaim_stage += 1;
        self.reclaim_after = Some(now + Duration::from_secs(10));
        self.route = Retry::default();
        true
    }
    pub(super) fn reclaim_waiting(&self, now: Instant) -> bool {
        self.reclaim_after.is_some_and(|t| now < t)
    }
    pub(super) fn self_resurrection_untried(&self) -> bool {
        self.release.attempts == 0 && self.self_resurrection_until.is_none()
    }
    pub(super) fn self_resurrection_waiting(&self, now: Instant) -> bool {
        self.self_resurrection_until
            .is_some_and(|deadline| now < deadline)
    }
    pub(super) fn note_self_resurrection(&mut self, now: Instant) {
        self.self_resurrection_until = Some(now + Duration::from_secs(3));
    }
    pub(super) fn release_due(&mut self, now: Instant) -> bool {
        self.release.due(now, &[2, 5, 10])
    }
    pub(super) fn query_due(&mut self, now: Instant) -> bool {
        self.query.due(now, &[2, 2, 5, 15, 30, 60, 120, 300])
    }
    pub(super) fn settled(&self, now: Instant) -> bool {
        self.ghost_since
            .is_some_and(|at| now.saturating_duration_since(at) >= Duration::from_secs(10))
    }
    pub(super) fn status(&self) -> Value {
        let mut data = json!(self.encounter);
        data["mode"] = json!(self.mode);
        let now = Instant::now();
        data["assessment_age_ms"] = json!(
            self.last_assessed
                .map(|at| now.saturating_duration_since(at).as_millis())
        );
        data["failed_escape_exits"] = json!(
            self.escape_failures
                .0
                .iter()
                .filter(|(_, until)| now < *until)
                .map(|(destination, until)| json!({
                    "destination": destination,
                    "remaining_ms": until.saturating_duration_since(now).as_millis(),
                }))
                .collect::<Vec<_>>()
        );
        data["post_death_ms"] = json!(
            self.protection
                .map(|t| t.saturating_duration_since(Instant::now()).as_millis())
        );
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
            json!({"target": target, "destination": destination, "budget_ms": TACTICAL_REPOSITION_BUDGET.as_millis()}),
        );
        true
    }

    fn tactical_still_viable(
        &self,
        snapshot: &Snapshot,
        encounter: &Encounter,
        now: Instant,
    ) -> bool {
        self.safety
            .caster_engagement
            .active
            .is_some_and(|(target, _, deadline)| {
                now < deadline
                    && wow_policy::combat::survival::caster_reposition_context(snapshot, encounter)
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
        let Some((target, spell, _)) = self.safety.caster_engagement.active else {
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
        let encounter = assess(
            &snapshot,
            |entry, at| self.safety.death_risks.matches(player, entry, at, now),
            self.safety
                .protection
                .is_some_and(|deadline| now < deadline),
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

    fn safety_route(&mut self, purpose: MovementPurpose, destinations: Vec<Vec3>) {
        let Some((&point, others)) = destinations.split_first() else {
            return;
        };
        let destination = self.local_world_position(point);
        let work = self.set_work(QuestWorkKey::TravelToObjective {
            quest: 0,
            objective: 0,
            destination,
        });
        self.queue_movement(point, 3., None, PlanOrigin::Recovery, work, purpose);
        if let Some(m) = self.pending_movement.as_mut() {
            m.alternate_destinations = others.to_vec();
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

    pub(super) fn route_to_corpse(
        &mut self,
        player: EntityId,
        from: WorldPosition,
        corpse: WorldPosition,
    ) {
        if !self
            .safety
            .route
            .due(Instant::now(), &[15, 30, 60, 120, 300])
        {
            return;
        }
        self.safety.corpse_target = Some(corpse);
        let Some(controller) = self.movement_controller.as_ref() else {
            return;
        };
        let mut points: Vec<_> = ring(corpse.point, self.safety.reclaim_radius() - 4.)
            .chain(std::iter::once(corpse.point))
            .filter_map(|point| {
                controller
                    .project_grounded_waypoint(WorldPosition { point, ..corpse })
                    .ok()
            })
            .filter(|&p| self.safe_reclaim_position(player, p, corpse))
            .map(|p| p.point)
            .collect();
        points.sort_by(|a, b| from.point.distance(*a).total_cmp(&from.point.distance(*b)));
        self.safety_route(MovementPurpose::CorpseRun, points);
        self.diagnostic(
            DiagnosticStream::Transition,
            "death_route",
            self.death_status(),
        );
    }

    pub(super) async fn tick_safety(&mut self, snapshot: &Snapshot) -> bool {
        let now = Instant::now();
        let protected = self.safety.protection.is_some_and(|t| now < t);
        let player = confirmed_death_risk_owner(&snapshot.state);
        let travel_goal = self
            .pending_movement
            .as_ref()
            .filter(|movement| {
                movement.resume_origin == PlanOrigin::SystemPolicy
                    && matches!(
                        movement.purpose,
                        MovementPurpose::SearchArea
                            | MovementPurpose::FrostmaneExploration
                            | MovementPurpose::EmptyQuestHub
                    )
            })
            .map(|movement| {
                if let QuestWorkKey::TurnIn { quest } = movement.work.key
                    && let Some(retry) = self
                        .turn_in_search_failures
                        .get(&quest)
                        .and_then(|failure| failure.retry.as_ref())
                {
                    return retry.goal;
                }
                movement.destination
            })
            .or_else(|| {
                self.safety
                    .escape_travel_goal
                    .filter(|(revision, _)| *revision == self.state.mission_revision)
                    .map(|(_, goal)| goal)
            });
        let mut encounter = assess_toward(
            snapshot,
            |entry, position| {
                self.safety
                    .death_risks
                    .matches(player, entry, position, now)
            },
            protected,
            travel_goal,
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
        } else if !escaping
            && encounter.player > 0
            && (encounter.decision == "flee" || protected)
            && self
                .safety
                .escape_retry
                .is_some_and(|deadline| now < deadline)
        {
            // No escape step is available this tick, but the player is still
            // under direct pressure. Let normal defense act while the route cools.
            "defend_escape_cooldown"
        } else if target.is_some()
            && (encounter.decision == "flee"
                || protected
                || (escaping && !encounter.can_end_escape_with_attackers(snapshot)))
        {
            "flee"
        } else {
            encounter.decision
        };
        self.safety.escape_travel_goal = (encounter.decision == "flee" || mode == "flee")
            .then_some(travel_goal)
            .flatten()
            .map(|goal| (self.state.mission_revision, goal));
        let event = (mode, target, encounter.player, encounter.companions);
        self.safety.caster_engagement.observe(target.is_some(), now);
        if self
            .safety
            .caster_engagement
            .quiet_since
            .is_some_and(|since| now.saturating_duration_since(since) >= TACTICAL_ENCOUNTER_QUIET)
        {
            self.safety.escape_pet_recall = EscapePetRecall::default();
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
            return true;
        }
        if tactical {
            self.stop_active_movement_for_handoff("tactical reposition yielded to defense")
                .await;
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
            if !redirect || self.safety.escape_retry.is_some_and(|t| now < t) {
                return true;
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
            self.stop_active_movement_for_handoff("survival state changed")
                .await;
        }
        match mode {
            "flee" => {
                self.pending_quest_action = None;
                self.finish_pending_facing("cancelled", "escape");
                if self.safety.escape_retry.is_some_and(|t| now < t) {
                    return true;
                }
                self.safety.escape_retry = Some(now + Duration::from_secs(2));
                let routes = self.safety.encounter.escape_routes.clone();
                if routes.is_empty() || !can_plan_escape {
                    self.waiting("no safer escape route available".into());
                    return self.safety.encounter.player == 0;
                }
                self.safety_route(MovementPurpose::Escape, routes);
                true
            }
            "recover" => {
                if self.maintenance_eligible()
                    && wow_policy::maintenance::select_player_recovery_item(snapshot).is_some()
                {
                    self.tick_maintenance().await;
                }
                true
            }
            "hold" => true,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        assert!(engine.tick_safety(&snapshot).await);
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
        assert!(engine.tick_safety(&snapshot).await);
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
        assert!(!engine.tick_safety(&snapshot).await);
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
        assert_eq!(
            engagement.active,
            Some((EntityId(1), 686, now + TACTICAL_REPOSITION_BUDGET))
        );
        engagement.observe(true, now + Duration::from_secs(8));
        assert!(engagement.tried);
        engagement.observe(false, now + Duration::from_secs(9));
        engagement.observe(true, now + Duration::from_secs(10));
        assert!(engagement.tried, "brief loss of sight cannot rearm a move");
        engagement.observe(false, now + Duration::from_secs(11));
        engagement.observe(true, now + Duration::from_secs(16));
        assert!(!engagement.tried);
    }

    #[test]
    fn repeated_death_risk_expires_and_remains_scoped_to_character_and_area() {
        let mut risks = DeathRisks::default();
        let now = Instant::now();
        let owner = EntityId(1);
        let position = WorldPosition {
            map: 1,
            ..Default::default()
        };
        risks.record(owner, 587, position, now);
        let shifted = WorldPosition {
            point: Vec3::new(20., 0., 0.),
            ..position
        };
        let repeated = now + Duration::from_secs(60);
        risks.record(owner, 587, shifted, repeated);
        assert_eq!(risks.recent.len(), 1);
        assert_eq!(risks.recent[0].position, position);
        let active = now + DEATH_RISK_TTL;
        assert!(risks.matches(Some(owner), 587, Some(position), active));
        assert!(!risks.matches(Some(EntityId(2)), 587, Some(position), active));
        assert!(!risks.matches(Some(owner), 588, Some(position), active));
        assert!(!risks.matches(Some(owner), 587, None, active));
        assert!(!risks.matches(Some(owner), 587, Some(position), repeated + DEATH_RISK_TTL));
        for entry in 1..=MAX_DEATH_RISKS as u32 {
            risks.record(owner, entry, position, repeated);
        }
        assert_eq!(risks.recent.len(), MAX_DEATH_RISKS);
        assert!(!risks.matches(Some(owner), 587, Some(position), repeated));
    }

    #[test]
    fn failed_escape_exit_cooldowns_are_local_timed_and_bounded() {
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
        assert!(!failures.blocked(at(1, 0., 0.), now + ESCAPE_FAILURE_TTL));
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
            assert!(safety.reclaim_waiting(now));
            assert!(!safety.reclaim_waiting(now + Duration::from_secs(11)));
        }
        assert!(!safety.retry_closer(now));
        safety.reset_route();
        assert_eq!(safety.reclaim_radius(), 32.);
    }
    #[test]
    fn release_waits_for_ghost_and_retries_are_bounded() {
        let mut s = Safety::default();
        let now = Instant::now();
        for i in 0..3 {
            assert!(s.release_due(now + Duration::from_secs(20 * i)));
        }
        assert!(!s.release_due(now + Duration::from_secs(90)));
        s.transition(PlayerLifeStatus::Ghost, Some(PlayerLifeStatus::Dead));
        assert!(!s.settled(now));
        assert!(s.settled(now + Duration::from_secs(11)));
        s.transition(PlayerLifeStatus::Alive, Some(PlayerLifeStatus::Ghost));
        assert!(s.protection.is_some());
        s.transition(PlayerLifeStatus::Dead, Some(PlayerLifeStatus::Alive));
        assert!(s.release_due(Instant::now()));
    }
}
