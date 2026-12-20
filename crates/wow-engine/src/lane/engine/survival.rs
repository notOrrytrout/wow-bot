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
    recent: Vec<u32>,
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
    pub(super) fn transition(
        &mut self,
        status: PlayerLifeStatus,
        previous: Option<PlayerLifeStatus>,
    ) {
        let now = Instant::now();
        match status {
            PlayerLifeStatus::Dead | PlayerLifeStatus::Ghost => {
                if !previous.is_some_and(PlayerLifeStatus::requires_recovery) {
                    self.recent = self
                        .encounter
                        .attackers
                        .iter()
                        .map(|a| a.entry)
                        .filter(|&entry| entry != 0)
                        .collect();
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
        position.map == corpse.map
            && position.point.distance(corpse.point) <= self.safety.reclaim_radius()
            && corpse_reclaim_is_safe(entities, player, position)
            && !entities.values().any(|e| {
                !e.is_dead()
                    && (e.target == Some(player) || self.safety.recent.contains(&e.entry))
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
        if !protected {
            self.safety.recent.clear();
        }
        let mut encounter = assess(snapshot, &self.safety.recent, protected);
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
