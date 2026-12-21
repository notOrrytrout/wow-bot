use super::*;
use wow_navigation::{MovementController, NavigationError, PlannedRoute};
use wow_policy::risk::routing::route_avoids_threats;

// Larger than the close-pull distances observed before escape. Do not
// approach existing nearby hostiles substantially closer on a detour.
const CLEARANCE: f32 = 22.0;
const APPROACH_ALLOWANCE: f32 = 0.0;
// Each batch samples a distinct pair of sides/longitudinal offsets.
const FLANKS: [(f32, [f32; 4]); 4] = [
    (0., [-48., 48., -64., 64.]),
    (12., [-80., 80., -105., 105.]),
    (42., [-64., 64., -90., 90.]),
    (-34., [-64., 64., -96., 96.]),
];
const MAX_REMEMBERED_THREATS: usize = 4;
const MATERIAL_POSITION_CHANGE: f32 = 40.;
const MATERIAL_THREAT_CHANGE: f32 = 8.;
const BACKTRACK_RANGE: std::ops::RangeInclusive<f32> = 8.0..=100.0;

pub(super) struct TurnInSearchFailure {
    pub(super) origin: WorldPosition,
    pub(super) retry: Option<TurnInRetry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DetourMode {
    Flank(usize),
    Backtrack,
}

impl DetourMode {
    pub(super) fn candidates(self) -> usize {
        match self {
            Self::Flank(batch) => FLANKS[batch].1.len(),
            Self::Backtrack => 1,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct TurnInAttempt {
    pub(super) mode: DetourMode,
    pub(super) remembered: Vec<Vec3>,
}

pub(super) struct TurnInRetry {
    pub(super) goal: WorldPosition,
    pub(super) remembered: Vec<Vec3>,
    prior_origin: Option<WorldPosition>,
    pub(super) next_at: Instant,
    batches: u32,
    next_profile: usize,
    backtrack_tried: bool,
    interrupted_flanks: u8,
    rejected_at: Option<(WorldPosition, Vec<Vec3>)>,
}

impl TurnInRetry {
    pub(super) fn new(
        goal: WorldPosition,
        prior_origin: Option<WorldPosition>,
        remembered: Vec<Vec3>,
        now: Instant,
    ) -> Self {
        Self {
            goal,
            remembered,
            prior_origin,
            next_at: now,
            batches: 0,
            next_profile: 0,
            backtrack_tried: false,
            interrupted_flanks: 0,
            rejected_at: None,
        }
    }

    fn cool_down(&mut self, now: Instant) {
        let seconds = (10_u64 << self.batches.saturating_sub(1).min(4)).min(120);
        self.next_at = now + Duration::from_secs(seconds);
    }

    pub(super) fn after_backtrack(&mut self, now: Instant) {
        self.next_at = now + Duration::from_secs(5);
    }

    pub(super) fn add_remembered(&mut self, points: &[Vec3]) {
        for &point in points {
            if self.remembered.len() >= MAX_REMEMBERED_THREATS {
                break;
            }
            if !self
                .remembered
                .iter()
                .any(|old| old.distance(point) < MATERIAL_THREAT_CHANGE)
            {
                self.remembered.push(point);
            }
        }
    }

    pub(super) fn interrupt(
        &mut self,
        attempt: &TurnInAttempt,
        now: Instant,
        dispatched_from: Option<WorldPosition>,
        live: &[Vec3],
    ) {
        self.cool_down(now);
        // A planning-only miss may be reconsidered later. An actually
        // walked-and-failed approach is barred until material evidence changes.
        if let (Some(from), DetourMode::Flank(batch)) = (dispatched_from, attempt.mode) {
            self.interrupted_flanks |= 1 << batch;
            self.rejected_at
                .get_or_insert_with(|| (from, live.to_vec()));
        }
    }

    pub(super) fn next_attempt(
        &mut self,
        player: WorldPosition,
        current: &[Vec3],
        now: Instant,
    ) -> Option<(WorldPosition, TurnInAttempt)> {
        if now < self.next_at {
            return None;
        }
        if self.rejected_at.as_ref().is_some_and(|(from, prior)| {
            from.map != player.map
                || from.point.distance(player.point) >= MATERIAL_POSITION_CHANGE
                || !same_threat_evidence(prior, current)
        }) {
            self.interrupted_flanks = 0;
            self.rejected_at = None;
        }
        if self.batches >= 2
            && !self.backtrack_tried
            && let Some(origin) = self.prior_origin.filter(|origin| {
                origin.map == player.map
                    && BACKTRACK_RANGE.contains(&origin.point.distance(player.point))
            })
        {
            self.backtrack_tried = true;
            self.cool_down(now);
            return Some((
                origin,
                TurnInAttempt {
                    mode: DetourMode::Backtrack,
                    remembered: self.remembered.clone(),
                },
            ));
        }
        let batch = (0..FLANKS.len())
            .map(|offset| (self.next_profile + offset) % FLANKS.len())
            .find(|&batch| self.interrupted_flanks & (1 << batch) == 0);
        // Keep rechecking stalled cases at the bounded long cadence, even
        // when every physical approach is barred on the current evidence.
        self.batches = self.batches.saturating_add(1);
        self.cool_down(now);
        let batch = batch?;
        self.next_profile = (batch + 1) % FLANKS.len();
        Some((
            self.goal,
            TurnInAttempt {
                mode: DetourMode::Flank(batch),
                remembered: self.remembered.clone(),
            },
        ))
    }
}

fn same_threat_evidence(before: &[Vec3], after: &[Vec3]) -> bool {
    let covered = |a: &[Vec3], b: &[Vec3]| {
        a.iter()
            .all(|p| b.iter().any(|q| p.distance(*q) < MATERIAL_THREAT_CHANGE))
    };
    covered(before, after) && covered(after, before)
}

pub(super) fn remembered_danger(
    encounter: &wow_policy::combat::survival::Encounter,
) -> Option<Vec<Vec3>> {
    let positions = encounter
        .attackers
        .iter()
        .filter_map(|threat| threat.position.filter(|point| point.is_finite()))
        .take(MAX_REMEMBERED_THREATS)
        .collect::<Vec<_>>();
    (!positions.is_empty()).then_some(positions)
}

impl LaneEngine {
    pub(super) fn queue_due_turn_in_retry(
        &mut self,
        quest: u32,
        player: WorldPosition,
        now: Instant,
    ) -> bool {
        let Some(failure) = self.turn_in_search_failures.get(&quest) else {
            return false;
        };
        if failure.origin.map != player.map || !self.can_retry_turn_in_around_danger(quest, now) {
            return false;
        }
        let Some(retry) = failure.retry.as_ref() else {
            return false;
        };
        let nearby = self
            .turn_in_danger(&[], player.map)
            .into_iter()
            .filter(|point| {
                retry
                    .remembered
                    .iter()
                    .any(|old| old.distance(*point) <= 100.)
            })
            .collect::<Vec<_>>();
        let Some((destination, attempt)) = self
            .turn_in_search_failures
            .get_mut(&quest)
            .and_then(|failure| failure.retry.as_mut())
            .and_then(|retry| retry.next_attempt(player, &nearby, now))
        else {
            self.waiting(
                "quest turn-in remains blocked; waiting for a different safe approach".into(),
            );
            return true;
        };
        let resume =
            (attempt.mode != DetourMode::Backtrack).then_some(GameplayCommand::QueryQuestGivers);
        let work = self.set_work(QuestWorkKey::TurnIn { quest });
        self.diagnostic(
            DiagnosticStream::Navigation,
            "quest_turn_in_detour_batch",
            serde_json::json!({"quest":quest,"mode":format!("{:?}", attempt.mode),
                "candidates":attempt.mode.candidates(),"from":player,"target":destination}),
        );
        self.queue_world_movement(
            destination,
            TURN_IN_SEARCH_RANGE,
            resume,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );
        if let Some(movement) = self.pending_movement.as_mut() {
            movement.turn_in_safe_anchor = Some(player);
            movement.turn_in_danger = Some(attempt);
        }
        true
    }

    pub(super) fn note_turn_in_detour_failure(&mut self, quest: u32, movement: &PendingMovement) {
        let Some(attempt) = movement.turn_in_danger.as_ref() else {
            return;
        };
        let current = self
            .turn_in_danger(&[], movement.destination.map)
            .into_iter()
            .filter(|point| {
                attempt
                    .remembered
                    .iter()
                    .any(|old| old.distance(*point) <= 100.)
            })
            .collect::<Vec<_>>();
        if let Some(retry) = self
            .turn_in_search_failures
            .get_mut(&quest)
            .and_then(|failure| failure.retry.as_mut())
        {
            let from = movement
                .lifecycle
                .dispatched
                .and(movement.turn_in_safe_anchor);
            retry.interrupt(attempt, Instant::now(), from, &current);
        }
    }

    pub(super) fn turn_in_danger(&self, remembered: &[Vec3], map: u32) -> Vec<Vec3> {
        remembered
            .iter()
            .copied()
            .chain(
                self.state
                    .authoritative
                    .entities
                    .0
                    .values()
                    .filter(|entity| {
                        entity.kind == wow_state::entities::EntityKind::Unit
                            && entity.hostile
                            && !entity.is_dead()
                    })
                    .filter_map(|entity| {
                        entity
                            .position
                            .filter(|p| p.map == map && p.point.is_finite())
                            .map(|p| p.point)
                    }),
            )
            .collect()
    }
}

pub(super) fn route_is_clear(start: Vec3, points: &[Vec3], danger: &[Vec3]) -> bool {
    route_avoids_threats(start, points, danger, CLEARANCE, APPROACH_ALLOWANCE)
}

pub(super) fn plan_alternate(
    controller: &MovementController,
    start: WorldPosition,
    destination: Vec3,
    attempt: &TurnInAttempt,
    danger: &[Vec3],
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<PlannedRoute, NavigationError> {
    let DetourMode::Flank(batch) = attempt.mode else {
        if cancelled() {
            return Err(NavigationError::RoutePlanningCancelled);
        }
        let plan = controller.plan_route_cancellable(start, destination, cancelled)?;
        return checked_arrival(&plan, start.point, destination, danger)
            .then_some(plan)
            .ok_or(NavigationError::RetryExhausted);
    };
    let Some(anchor) = attempt.remembered.first() else {
        return Err(NavigationError::RetryExhausted);
    };
    let dx = destination.x - start.point.x;
    let dy = destination.y - start.point.y;
    let span = dx.hypot(dy);
    if !span.is_finite() || span < 1.0 {
        return Err(NavigationError::InvalidCoordinate);
    }
    let started_at = Instant::now();
    let cancelled = || cancelled() || started_at.elapsed() >= ROUTE_PLAN_DEADLINE;
    let (ahead, offsets) = FLANKS[batch];
    for offset in offsets {
        if cancelled() {
            return Err(NavigationError::RoutePlanningCancelled);
        }
        let waypoint = Vec3::new(
            anchor.x + (dx * ahead - dy * offset) / span,
            anchor.y + (dy * ahead + dx * offset) / span,
            anchor.z,
        );
        if let Ok(plan) = controller.plan_ground_route_via(start, waypoint, destination, &cancelled)
            && checked_arrival(&plan, start.point, destination, danger)
        {
            return Ok(plan);
        }
    }
    Err(NavigationError::RetryExhausted)
}

fn checked_arrival(plan: &PlannedRoute, from: Vec3, to: Vec3, danger: &[Vec3]) -> bool {
    plan.points()
        .last()
        .is_some_and(|end| turn_in_search_arrived(*end, to))
        && route_is_clear(from, plan.points(), danger)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pos(x: f32, y: f32) -> WorldPosition {
        WorldPosition {
            map: 0,
            point: Vec3::new(x, y, 0.),
            ..Default::default()
        }
    }

    #[test]
    fn cooled_batches_change_flanks_and_backtrack_only_once() {
        let mut now = Instant::now();
        let goal = pos(300., 0.);
        let prior = pos(0., 0.);
        let player = pos(30., 0.);
        let known = [pos(60., 0.).point];
        let mut retry = TurnInRetry::new(goal, Some(prior), known.to_vec(), now);
        for batch in [0, 1] {
            let (destination, attempt) = retry.next_attempt(player, &known, now).unwrap();
            assert_eq!(
                (destination, attempt.mode),
                (goal, DetourMode::Flank(batch))
            );
            assert!(retry.next_attempt(player, &known, now).is_none());
            now = retry.next_at;
        }
        let (destination, backtrack) = retry.next_attempt(player, &known, now).unwrap();
        assert_eq!(
            (destination, backtrack.mode),
            (prior, DetourMode::Backtrack)
        );
        assert_eq!(retry.goal, goal);
        retry.after_backtrack(now);
        for _ in 0..12 {
            now = retry.next_at;
            let (destination, attempt) = retry.next_attempt(player, &known, now).unwrap();
            assert_eq!(destination, goal);
            assert!(matches!(attempt.mode, DetourMode::Flank(_)));
            assert!(retry.next_at - now <= Duration::from_secs(120));
            assert!(retry.next_at - now >= Duration::from_secs(10));
        }
    }

    #[test]
    fn physically_interrupted_flanks_stay_barred_until_evidence_changes() {
        let now = Instant::now();
        let player = pos(0., 0.);
        let goal = pos(300., 0.);
        let known = [pos(40., 0.).point];
        let mut retry = TurnInRetry::new(goal, None, known.to_vec(), now);
        for batch in 0..FLANKS.len() {
            let at = retry.next_at;
            let (_, attempt) = retry.next_attempt(player, &known, at).unwrap();
            assert_eq!(attempt.mode, DetourMode::Flank(batch));
            retry.interrupt(&attempt, at, Some(player), &known);
        }
        for _ in 0..2 {
            assert!(retry.next_attempt(player, &known, retry.next_at).is_none());
        }
        let minor = [pos(41., 0.).point];
        assert!(retry.next_attempt(player, &minor, retry.next_at).is_none());
        let changed = [pos(55., 0.).point];
        let (destination, attempt) = retry.next_attempt(player, &changed, retry.next_at).unwrap();
        assert_eq!(destination, goal);
        assert!(matches!(attempt.mode, DetourMode::Flank(_)));
        assert_eq!(attempt.remembered, known); // Still screens the remembered aggro area.
    }

    #[tokio::test]
    #[ignore = "requires WOW_TEST_DATA with local maps and mmaps"]
    async fn quest_2160_escape_tries_a_clear_joined_route_to_the_original_hint() {
        let data = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = MovementController::new_with_mmaps(
            wow_navigation::TerrainSampler::new(data.join("maps")).unwrap(),
            data.join("mmaps"),
        )
        .unwrap();
        let start = WorldPosition {
            map: 0,
            point: Vec3::new(-5701.93, -204.06, 361.226),
            ..Default::default()
        };
        let danger = [
            Vec3::new(-5669.40, -256.37, 368.06),
            Vec3::new(-5679.29, -270.96, 366.40),
        ];
        let quest = 2160;
        let destination =
            wow_policy::questing::static_hints::nearest_turn_in(quest, start.map, start.point)
                .unwrap();
        let direct = controller
            .plan_route_cancellable(start, destination, &|| false)
            .unwrap();
        assert!(!route_is_clear(start.point, direct.points(), &danger));
        let attempt = TurnInAttempt {
            mode: DetourMode::Flank(0),
            remembered: danger[..1].to_vec(),
        };
        let plan = plan_alternate(&controller, start, destination, &attempt, &danger, &|| {
            false
        })
        .expect("the replay has a joined route clear of both recorded hostiles");
        assert!(route_is_clear(start.point, plan.points(), &danger));
        assert!(turn_in_search_arrived(
            *plan.points().last().unwrap(),
            destination
        ));
        for point in [
            Vec3::new(-5700.172, -200.7652, 362.05566), // stopped in the woods
            Vec3::new(-5701.249, -226.42513, 363.27512), // recorded retreat endpoint
        ] {
            let after_escape = WorldPosition { point, ..start };
            let plan = plan_alternate(
                &controller,
                after_escape,
                destination,
                &attempt,
                &danger,
                &|| false,
            )
            .expect("the joined route remains available after fleeing");
            assert!(route_is_clear(after_escape.point, plan.points(), &danger));
            assert!(turn_in_search_arrived(
                *plan.points().last().unwrap(),
                destination
            ));
        }
        assert!(matches!(
            plan_alternate(&controller, start, destination, &attempt, &danger, &|| true),
            Err(NavigationError::RoutePlanningCancelled)
        ));
        let blocked_destination = [danger[0], danger[1], destination];
        assert!(matches!(
            plan_alternate(
                &controller,
                start,
                destination,
                &attempt,
                &blocked_destination,
                &|| false
            ),
            Err(NavigationError::RetryExhausted)
        ));
        let second_attempt = TurnInAttempt {
            mode: DetourMode::Flank(1),
            remembered: attempt.remembered.clone(),
        };
        let later_plan = plan_alternate(
            &controller,
            start,
            destination,
            &second_attempt,
            &danger,
            &|| false,
        )
        .expect("the next distinct batch recovers when the temporary live blocker clears");
        assert!(checked_arrival(
            &later_plan,
            start.point,
            destination,
            &danger
        ));
        let backtrack = TurnInAttempt {
            mode: DetourMode::Backtrack,
            remembered: attempt.remembered.clone(),
        };
        let from = WorldPosition {
            point: Vec3::new(-5701.249, -226.42513, 363.27512),
            ..start
        };
        let backtrack_plan =
            plan_alternate(&controller, from, start.point, &backtrack, &danger, &|| {
                false
            })
            .expect("the recorded retreat can also safely return to the prior observed anchor");
        assert!(checked_arrival(
            &backtrack_plan,
            from.point,
            start.point,
            &danger
        ));

        use wow_state::entities::{EntityKind, EntityState};
        let parked = WorldPosition {
            point: Vec3::new(-5700.172, -200.7652, 362.05566),
            ..start
        };
        let player = EntityId(3159);
        let attacker = EntityId(9);
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.capabilities.class_id = Some(1);
        state.position.player = Some(parked);
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                position: Some(parked),
                level: Some(4),
                health: Some((198, 198)),
                ..Default::default()
            },
        );
        state.quests.active.insert(
            quest,
            wow_state::quests::QuestProgress {
                complete: true,
                ..Default::default()
            },
        );
        let (engine, _proxy) =
            super::super::tests::test_engine(Mission::quest(MissionId(1)), state);
        let mut engine = engine.with_movement_controller(controller);
        assert!(
            engine.turn_in_search_failures.is_empty(),
            "new worker has no remembered danger"
        );
        assert!(engine.tick_complete_quest(quest).await);
        let direct = engine.pending_movement.as_mut().unwrap();
        assert!(direct.turn_in_danger.is_none());
        direct.lifecycle.first_dispatched_position = Some(parked.point);
        let at_aggro = WorldPosition {
            point: Vec3::new(-5689.003, -255.98927, 363.27515),
            ..parked
        };
        engine.state.authoritative.position.player = Some(at_aggro);
        engine.state.authoritative.entities.0.insert(
            attacker,
            EntityState {
                id: attacker,
                entry: 1134,
                kind: EntityKind::Unit,
                target: Some(player),
                hostile: true,
                position: Some(WorldPosition {
                    point: danger[0],
                    ..parked
                }),
                health: Some((100, 100)),
                level: Some(8),
                ..Default::default()
            },
        );
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(engine.tick_safety(&snapshot).await);
        assert!(
            engine
                .pending_movement
                .as_ref()
                .is_some_and(|moving| moving.purpose == MovementPurpose::Escape)
        );
        assert_eq!(
            engine.turn_in_search_failures[&quest]
                .retry
                .as_ref()
                .unwrap()
                .remembered,
            danger[..1]
        );

        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&attacker)
            .unwrap()
            .target = None;
        engine.state.authoritative.position.player = Some(WorldPosition {
            point: Vec3::new(-5701.249, -226.42513, 363.27512),
            ..parked
        });
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(!engine.tick_safety(&snapshot).await);
        assert_eq!(engine.fallback_quest_turn_in(Instant::now()), Some(quest));
        assert!(engine.tick_complete_quest(quest).await);
        let movement = engine.pending_movement.as_ref().unwrap();
        assert_eq!(movement.destination.point, destination);
        assert_eq!(
            movement.turn_in_danger.as_ref().unwrap().remembered,
            danger[..1]
        );
        assert_eq!(engine.fallback_quest_turn_in(Instant::now()), None);
    }
}
