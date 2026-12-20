use super::*;
use serde_json::{Value, json};
use wow_policy::combat::survival::{Encounter, assess, ring};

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

#[derive(Default)]
pub(super) struct Safety {
    pub(super) encounter: Encounter,
    pub(super) corpse_target: Option<WorldPosition>,
    release: Retry,
    query: Retry,
    route: Retry,
    reclaim_stage: usize,
    reclaim_after: Option<Instant>,
    ghost_since: Option<Instant>,
    protection: Option<Instant>,
    escape_retry: Option<Instant>,
    escape_failures: EscapeFailures,
    death_risks: DeathRisks,
    mode: &'static str,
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
            Self::SurvivalApproach | Self::CorpseRun | Self::Escape
        )
    }
}

impl Safety {
    pub(super) fn record_death(&mut self, state: &wow_state::AuthoritativeState) {
        let Some((player, at)) = state
            .session
            .character_guid
            .map(EntityId)
            .zip(state.position.player)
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
                    self.escape_failures = EscapeFailures::default();
                    self.release = Retry::default();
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
        let entities = &self.state.authoritative.entities.0;
        let now = Instant::now();
        position.map == corpse.map
            && position.point.distance(corpse.point) <= self.safety.reclaim_radius()
            && corpse_reclaim_is_safe(entities, player, position)
            && !entities.values().any(|e| {
                !e.is_dead()
                    && (e.target == Some(player)
                        || (e.kind == wow_state::entities::EntityKind::Unit
                            && self.safety.death_risks.matches(
                                Some(player),
                                e.entry,
                                e.position,
                                now,
                            )))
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
        let player = snapshot.state.session.character_guid.map(EntityId);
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
        } else if target.is_some() && (escaping || encounter.decision == "flee" || protected) {
            "flee"
        } else {
            encounter.decision
        };
        let event = (mode, target, encounter.player, encounter.companions);
        self.safety.encounter = encounter;
        self.safety.mode = mode;
        if self.safety.last_event != Some(event) {
            self.safety.last_event = Some(event);
            self.diagnostic(
                DiagnosticStream::Transition,
                "combat_survival_decision",
                self.safety.status(),
            );
        }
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
            self.stop_active_movement_for_handoff("survival state changed")
                .await;
        }
        match mode {
            "flee" => {
                self.pending_quest_action = None;
                self.pending_facing = None;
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
