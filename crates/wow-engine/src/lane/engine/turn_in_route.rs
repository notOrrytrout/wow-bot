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
const REMEMBERED_RECHECK_RADIUS: f32 = 5.;
const MAX_RETRY_WAIT: Duration = Duration::from_secs(10);
const BACKTRACK_RANGE: std::ops::RangeInclusive<f32> = 8.0..=100.0;

pub(super) struct TurnInSearchFailure {
    pub(super) origin: WorldPosition,
    pub(super) scope: TurnInRetryScope,
    pub(super) retry: Option<TurnInRetry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DetourMode {
    Flank(usize),
    GeometryFlank(usize),
    Backtrack,
}

impl DetourMode {
    pub(super) fn candidates(self) -> usize {
        match self {
            Self::Flank(batch) | Self::GeometryFlank(batch) => FLANKS[batch].1.len(),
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
    geometry_only: bool,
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
            geometry_only: false,
            batches: 0,
            next_profile: 0,
            backtrack_tried: false,
            interrupted_flanks: 0,
            rejected_at: None,
        }
    }

    /// A geometry failure has no fabricated threat anchor. Try each existing
    /// flank profile once, then await a changed position or real giver.
    pub(super) fn for_geometry(goal: WorldPosition, now: Instant) -> Self {
        let mut retry = Self::new(goal, None, Vec::new(), now);
        retry.geometry_only = true;
        retry
    }

    pub(super) fn geometry_only(&self) -> bool {
        self.geometry_only
    }

    pub(super) fn ready(&self, now: Instant) -> bool {
        now >= self.next_at && (!self.geometry_only || self.batches < FLANKS.len() as u32)
    }

    fn cool_down(&mut self, now: Instant) {
        // Geometry profiles are distinct and exhausted after one pass.
        // Only a threat detour can repeat a profile and needs a cooldown.
        if self.geometry_only {
            return;
        }
        let delay = if self.batches <= 1 {
            Duration::from_secs(5)
        } else {
            MAX_RETRY_WAIT
        };
        self.next_at = now + delay;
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
        if let (Some(from), DetourMode::Flank(batch) | DetourMode::GeometryFlank(batch)) =
            (dispatched_from, attempt.mode)
        {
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
        if !self.ready(now) {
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
        if self.batches >= 1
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
        // Keep rechecking stalled cases at the bounded cadence, even
        // when every physical approach is barred on the current evidence.
        self.batches = self.batches.saturating_add(1);
        self.cool_down(now);
        let batch = batch?;
        self.next_profile = (batch + 1) % FLANKS.len();
        Some((
            self.goal,
            TurnInAttempt {
                mode: if self.geometry_only {
                    DetourMode::GeometryFlank(batch)
                } else {
                    DetourMode::Flank(batch)
                },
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
        if failure.origin.map != player.map
            || !self.turn_in_search_hint_in_failed_area(quest, player)
            || !self.can_retry_turn_in_alternate(quest, now)
        {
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
        use wow_state::{entities::EntityKind, group::GroupLifecycle};
        let state = &self.state.authoritative;
        let hostiles = state
            .entities
            .0
            .values()
            .filter_map(|entity| {
                let p = entity.position?;
                (entity.kind == EntityKind::Unit
                    && entity.hostile
                    && p.map == map
                    && p.point.is_finite())
                .then_some((entity, p.point))
            })
            .collect::<Vec<_>>();
        let player = self
            .authoritative_player_id()
            .and_then(|id| state.entities.0.get(&id));
        let can_handle_one = player.filter(|player| {
            self.state
                .mission
                .permissions
                .contains(PermissionSet::COMBAT)
                && state.group.lifecycle == GroupLifecycle::Solo
                && player.in_combat() == Some(false)
                && player
                    .health
                    .and_then(|(hp, max)| whole_percent(hp, max))
                    .is_some_and(|hp| hp >= 75)
                && player.power_type.is_some_and(|kind| {
                    kind != 0
                        || player
                            .power
                            .and_then(|(power, max)| whole_percent(power, max))
                            .is_some_and(|mana| mana >= 45)
                })
        });
        let manageable_level_gap = if state.capabilities.class_id == Some(1) {
            wow_policy::combat::survival::WARRIOR_LONE_ENEMY_FLEE_LEVEL_GAP - 1
        } else {
            1
        };
        let (mut danger, mut cleared) = (Vec::new(), Vec::new());
        for &(enemy, point) in &hostiles {
            if enemy.is_dead() {
                cleared.push(point);
                continue;
            }
            let manageable = can_handle_one.is_some_and(|player| {
                player.level.zip(enemy.level).is_some_and(|(ours, theirs)| {
                    ours > 0 && theirs > 0 && theirs <= ours.saturating_add(manageable_level_gap)
                }) && enemy.in_combat() == Some(false)
                    && enemy
                        .health
                        .zip(player.health)
                        .is_some_and(|((hp, max), (_, our_max))| {
                            hp > 0 && hp <= max && max <= our_max
                        })
                    && !hostiles.iter().any(|&(other, p)| {
                        other.id != enemy.id && !other.is_dead() && point.distance(p) <= CLEARANCE
                    })
            });
            if manageable {
                cleared.push(point);
            } else {
                danger.push(point);
            }
        }
        // A matching fresh observation may clear an old danger point.
        // Missing evidence is not a clearance, and live blockers always win.
        danger.extend(remembered.iter().copied().filter(|old| {
            !cleared
                .iter()
                .any(|point| old.distance(*point) <= REMEMBERED_RECHECK_RADIUS)
        }));
        danger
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
    let batch = match attempt.mode {
        DetourMode::Flank(batch) | DetourMode::GeometryFlank(batch) => Some(batch),
        DetourMode::Backtrack => None,
    };
    let Some(batch) = batch else {
        if cancelled() {
            return Err(NavigationError::RoutePlanningCancelled);
        }
        let plan = controller.plan_route_cancellable(start, destination, cancelled)?;
        return checked_arrival(&plan, start.point, destination, danger)
            .then_some(plan)
            .ok_or(NavigationError::RetryExhausted);
    };
    let waypoints = flank_waypoints(start, destination, attempt, batch)?;
    let started_at = Instant::now();
    let interruption = || flank_planning_interruption(started_at, cancelled);
    let route_cancelled = || interruption().is_some();
    // The normal path can become useful once the original danger is cleared.
    // Try it in only one profile so a physically interrupted route is not
    // immediately repeated under the names of the other flank profiles.
    if batch == 0
        && !matches!(attempt.mode, DetourMode::GeometryFlank(_))
        && attempt.remembered.iter().all(|old| !danger.contains(old))
        && let Ok(plan) = controller.plan_route_cancellable(start, destination, &route_cancelled)
        && checked_arrival(&plan, start.point, destination, danger)
    {
        return interruption().map_or(Ok(plan), Err);
    }
    for (_, waypoint) in waypoints {
        if let Some(cause) = interruption() {
            return Err(cause);
        }
        if let Ok(plan) =
            controller.plan_ground_route_via(start, waypoint, destination, &route_cancelled)
            && checked_arrival(&plan, start.point, destination, danger)
        {
            return interruption().map_or(Ok(plan), Err);
        }
    }
    // A candidate can hit the batch limit during the final planner call.
    Err(interruption().unwrap_or(NavigationError::RetryExhausted))
}

fn flank_waypoints(
    start: WorldPosition,
    destination: Vec3,
    attempt: &TurnInAttempt,
    batch: usize,
) -> Result<[(f32, Vec3); 4], NavigationError> {
    // For a looped or otherwise invalid geometric corridor, sample ordinary
    // flank waypoints about the route midpoint. These are planning candidates,
    // never asserted walkable surfaces; the same ground planner validates them.
    let anchor = if matches!(attempt.mode, DetourMode::GeometryFlank(_)) {
        Vec3::new(
            (start.point.x + destination.x) * 0.5,
            (start.point.y + destination.y) * 0.5,
            (start.point.z + destination.z) * 0.5,
        )
    } else {
        *attempt
            .remembered
            .first()
            .ok_or(NavigationError::RetryExhausted)?
    };
    let dx = destination.x - start.point.x;
    let dy = destination.y - start.point.y;
    let span = dx.hypot(dy);
    if !span.is_finite() || span < 1.0 {
        return Err(NavigationError::InvalidCoordinate);
    }
    let (ahead, offsets) = FLANKS[batch];
    // Keep the first geometry retry local when the target is inside the first flank.
    // Later batches and threat detours keep their full clearance.
    let offsets = if matches!(attempt.mode, DetourMode::GeometryFlank(0)) && span < offsets[0].abs()
    {
        let side = span / 6.;
        [-side, side, -2. * side, 2. * side]
    } else {
        offsets
    };
    Ok(offsets.map(|offset| {
        (
            offset,
            Vec3::new(
                anchor.x + (dx * ahead - dy * offset) / span,
                anchor.y + (dy * ahead + dx * offset) / span,
                anchor.z,
            ),
        )
    }))
}

pub(super) struct GeometryFlankRequest<'a> {
    pub(super) start: WorldPosition,
    pub(super) destination: Vec3,
    pub(super) attempt: &'a TurnInAttempt,
    pub(super) danger: &'a [Vec3],
}

/// Compare the same original geometry recovery flank batch. No ordinary raw
/// path is retried here: this is recovery for a previously failed raw route.
/// Existing arrival and live threat gates precede the shared checked-prefix
/// and risk admission, and only comparable projected endpoints are ranked.
pub(super) fn compare_geometry_flanks(
    controller: &MovementController,
    request: GeometryFlankRequest<'_>,
    control: RouteComparisonControl<'_>,
    validate: impl Fn(&PlannedRoute, &(dyn Fn() -> bool + Sync)) -> Result<(), RouteCandidateRejection>,
    report: impl FnMut(serde_json::Value),
) -> Result<PlannedRoute, RouteCandidateRejection> {
    let GeometryFlankRequest {
        start,
        destination,
        attempt,
        danger,
    } = request;
    let DetourMode::GeometryFlank(batch) = attempt.mode else {
        return Err(NavigationError::RetryExhausted.into());
    };
    let candidates=flank_waypoints(start,destination,attempt,batch)?.into_iter().map(|(offset,waypoint)|RouteComparisonSpec {value:waypoint,diagnostic:serde_json::json!({"geometry_flank":{"batch":batch,"offset":offset,"waypoint":waypoint}}),routine_variation:false}).collect();
    compare_route_candidate_batch(
        RouteComparisonBatch {
            origin: start,
            candidates,
            variation_straightness: None,
            winner_phase: "geometry_flank_comparison_winner",
            validation_scope: "geometry_flank_arrival_threat_risk_integrity_and_bounded_ground_prefix_not_whole_route",
        },
        control,
        |waypoint, cancelled| {
            controller.plan_ground_route_via(start, waypoint, destination, cancelled)
        },
        |plan, cancelled| {
            if let Some(reason) = checked_arrival_rejection(plan, start.point, destination, danger)
            {
                return Err(RouteCandidateRejection {
                    reason,
                    error: NavigationError::RetryExhausted.into(),
                });
            }
            validate(plan, cancelled).map(|_| None)
        },
        report,
    )
}

fn flank_planning_interruption(
    started_at: Instant,
    cancelled: &dyn Fn() -> bool,
) -> Option<NavigationError> {
    if cancelled() {
        Some(NavigationError::RoutePlanningCancelled)
    } else if started_at.elapsed() >= ROUTE_PLAN_DEADLINE {
        Some(NavigationError::RoutePlanningDeadlineExceeded)
    } else {
        None
    }
}

fn checked_arrival_rejection(
    plan: &PlannedRoute,
    from: Vec3,
    to: Vec3,
    danger: &[Vec3],
) -> Option<&'static str> {
    if let Some(issue) = plan.integrity_issue() {
        return Some(issue);
    }
    if !plan
        .points()
        .last()
        .is_some_and(|end| turn_in_search_arrived(*end, to))
    {
        return Some("turn_in_arrival_envelope_unconfirmed");
    }
    if !route_is_clear(from, plan.points(), danger) {
        return Some("turn_in_threat_route_rejected");
    }
    None
}

fn checked_arrival(plan: &PlannedRoute, from: Vec3, to: Vec3, danger: &[Vec3]) -> bool {
    checked_arrival_rejection(plan, from, to, danger).is_none()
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
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn recorded_distance_move23_compares_actual_geometry_flank_candidates() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = MovementController::new_with_mmaps_and_vmaps(
            wow_navigation::TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap();
        // Persistent TEST2 run1798153364504-61569 seq520/522 move23.
        // Geometry-only replay: historical observed hostile snapshot is not
        // available, so no result claims actual risk authorization.
        let start = WorldPosition {
            map: 0,
            point: Vec3::new(-8951.959, -136.403_03, 83.419_22),
            orientation: 2.862_996_3,
        };
        let destination = Vec3::new(-8902.59, -162.606, 82.0223);
        let danger = [];
        let inspect = |label: &str, result: &Result<PlannedRoute, NavigationError>| match result {
            Ok(plan) => eprintln!(
                "move23 {label}: lengths={:?} points={} geometry_only_arrival={} integrity={:?} physical_prefix={:?}",
                plan.measurements(start),
                plan.points().len(),
                checked_arrival(plan, start.point, destination, &danger),
                plan.integrity_issue(),
                controller.preview_ground_route_prefix(plan, start, 0.98, 5., true, &|| false)
            ),
            Err(error) => eprintln!("move23 {label}: failure={error:?}"),
        };
        inspect(
            "direct target",
            &controller.plan_route_cancellable(start, destination, &|| false),
        );
        let batch = 0;
        let attempt = TurnInAttempt {
            mode: DetourMode::GeometryFlank(batch),
            remembered: Vec::new(),
        };
        for (offset, waypoint) in flank_waypoints(start, destination, &attempt, batch).unwrap() {
            eprintln!("move23 actual geometry offset {offset} requested waypoint {waypoint:?}");
            inspect(
                "geometry via",
                &controller.plan_ground_route_via(start, waypoint, destination, &|| false),
            );
        }
        let actual = plan_alternate(
            &controller,
            start,
            destination,
            &TurnInAttempt {
                mode: DetourMode::GeometryFlank(batch),
                remembered: Vec::new(),
            },
            &danger,
            &|| false,
        );
        inspect("existing geometry-only selected", &actual);
        assert!(
            actual.is_ok(),
            "captured route had an installed geometry alternate; replay differs: {actual:?}"
        );
        let mut records = Vec::new();
        let request = || GeometryFlankRequest {
            start,
            destination,
            attempt: &attempt,
            danger: &danger,
        };
        let validate = |plan: &PlannedRoute, cancelled: &(dyn Fn() -> bool + Sync)| {
            controller
                .preview_ground_route_prefix(plan, start, 0.98, 5., true, cancelled)
                .map(|_| ())
                .map_err(|failure| RouteCandidateRejection::from(failure.error))
        };
        let selected = compare_geometry_flanks(
            &controller,
            request(),
            RouteComparisonControl {
                interruption: &|| Ok(()),
                optional_budget_expired: &|| false,
            },
            validate,
            |record| records.push(record),
        )
        .unwrap();
        assert_eq!(
            records.iter().filter(|r| r["phase"] == "candidate").count(),
            4
        );
        assert_eq!(
            records.last().unwrap()["candidate"]["geometry_flank"]["offset"],
            48.
        );
        assert_eq!(
            records.last().unwrap()["physical_necessity_vs_straight_chord"],
            "unknown"
        );
        assert!(
            (selected
                .measurements(start)
                .unwrap()
                .planned_polyline
                .three_d_yards
                - 135.53354)
                .abs()
                < 0.05
        );
        for record in &records {
            eprintln!("move23 comparison {record}");
        }
        let dangerous = [destination];
        let mut denied = Vec::new();
        assert!(
            compare_geometry_flanks(
                &controller,
                GeometryFlankRequest {
                    start,
                    destination,
                    attempt: &attempt,
                    danger: &dangerous
                },
                RouteComparisonControl {
                    interruption: &|| Ok(()),
                    optional_budget_expired: &|| false
                },
                |_, _| panic!("threat rejection is earlier than prefix"),
                |record| denied.push(record)
            )
            .is_err()
        );
        assert!(
            denied
                .iter()
                .any(|r| r["reason"] == "turn_in_threat_route_rejected")
        );
        assert!(
            !denied
                .iter()
                .any(|r| r["phase"] == "geometry_flank_comparison_winner")
        );
        let validated = std::sync::atomic::AtomicBool::new(false);
        let mut incomplete = Vec::new();
        assert!(
            compare_geometry_flanks(
                &controller,
                request(),
                RouteComparisonControl {
                    interruption: &|| Ok(()),
                    optional_budget_expired: &|| validated
                        .load(std::sync::atomic::Ordering::Relaxed)
                },
                |plan, cancelled| {
                    validate(plan, cancelled)?;
                    validated.store(true, std::sync::atomic::Ordering::Relaxed);
                    Ok(())
                },
                |record| incomplete.push(record)
            )
            .is_ok()
        );
        assert_eq!(incomplete.last().unwrap()["comparison_incomplete"], true);
        assert_eq!(
            incomplete.last().unwrap()["reason"],
            "best_checked_before_optional_budget"
        );
        let cancelled = compare_geometry_flanks(
            &controller,
            request(),
            RouteComparisonControl {
                interruption: &|| Err(NavigationError::RoutePlanningDeadlineExceeded),
                optional_budget_expired: &|| false,
            },
            |_, _| panic!("hard deadline cannot validate"),
            |_| {},
        )
        .unwrap_err();
        assert_eq!(
            cancelled.error,
            RoutePlanError::Navigation(NavigationError::RoutePlanningDeadlineExceeded)
        );
    }

    #[test]
    fn geometry_only_turn_in_attempts_use_each_flank_once_and_then_yield() {
        let now = Instant::now();
        let goal = pos(126., 0.);
        let player = pos(0., 0.);
        let mut retry = TurnInRetry::for_geometry(goal, now);
        assert!(retry.geometry_only());
        assert!(retry.ready(now));
        for batch in 0..FLANKS.len() {
            let (destination, attempt) = retry.next_attempt(player, &[], now).unwrap();
            assert_eq!(destination, goal);
            assert_eq!(attempt.mode, DetourMode::GeometryFlank(batch));
            assert!(attempt.remembered.is_empty(), "do not invent threats");
            retry.interrupt(&attempt, now, None, &[]);
            assert_eq!(retry.ready(now), batch + 1 < FLANKS.len());
        }
        let later = retry.next_at + Duration::from_secs(600);
        assert!(!retry.ready(later));
        assert!(retry.next_attempt(player, &[], later).is_none());
    }

    #[test]
    fn flank_budget_distinguishes_deadline_from_external_cancellation() {
        let expired = Instant::now() - ROUTE_PLAN_DEADLINE;
        assert_eq!(
            flank_planning_interruption(expired, &|| false),
            Some(NavigationError::RoutePlanningDeadlineExceeded)
        );
        assert_eq!(
            flank_planning_interruption(expired, &|| true),
            Some(NavigationError::RoutePlanningCancelled)
        );
    }

    #[test]
    fn cancellation_at_the_end_of_a_flank_batch_is_not_exhaustion() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // All flank plans fail deterministically without navigation data.
        let terrain = wow_navigation::TerrainSampler::new(std::env::temp_dir()).unwrap();
        let controller = MovementController::new(terrain);
        let start = pos(0., 0.);
        let goal = pos(300., 0.).point;
        let attempt = TurnInAttempt {
            mode: DetourMode::Flank(1),
            remembered: vec![pos(60., 0.).point],
        };
        let checks = AtomicUsize::new(0);
        let result = plan_alternate(&controller, start, goal, &attempt, &[], &|| {
            checks.fetch_add(1, Ordering::Relaxed);
            false
        });
        assert!(matches!(result, Err(NavigationError::RetryExhausted)));
        let last_check = checks.swap(0, Ordering::Relaxed) - 1;
        let result = plan_alternate(&controller, start, goal, &attempt, &[], &|| {
            checks.fetch_add(1, Ordering::Relaxed) >= last_check
        });
        assert!(matches!(
            result,
            Err(NavigationError::RoutePlanningCancelled)
        ));
    }

    #[test]
    fn cooled_batches_change_flanks_and_backtrack_only_once() {
        let mut now = Instant::now();
        let goal = pos(300., 0.);
        let prior = pos(0., 0.);
        let player = pos(30., 0.);
        let known = [pos(60., 0.).point];
        let mut retry = TurnInRetry::new(goal, Some(prior), known.to_vec(), now);
        let (destination, attempt) = retry.next_attempt(player, &known, now).unwrap();
        assert_eq!((destination, attempt.mode), (goal, DetourMode::Flank(0)));
        assert!(retry.next_attempt(player, &known, now).is_none());
        assert_eq!(retry.next_at - now, Duration::from_secs(5));
        now = retry.next_at;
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
            assert!(retry.next_at - now <= MAX_RETRY_WAIT);
            assert!(retry.next_at - now >= Duration::from_secs(10));
        }
    }

    #[test]
    fn route_screens_packs_dangerous_enemies_and_unknowns_but_not_one_manageable_enemy() {
        use super::super::tests::test_engine;
        use wow_state::{
            AuthoritativeState,
            entities::{EntityKind, EntityState},
        };

        let mut state = AuthoritativeState::default();
        state.session.character_guid = Some(1);
        state.position.player = Some(pos(0., 0.));
        state.capabilities.class_id = Some(1);
        state.entities.0.insert(
            EntityId(1),
            EntityState {
                id: EntityId(1),
                kind: EntityKind::Player,
                health: Some((100, 100)),
                level: Some(4),
                power_type: Some(1),
                unit_flags: Some(0),
                ..Default::default()
            },
        );
        for (id, x, level) in [(2, 30., Some(6)), (3, 90., Some(7)), (4, 140., None)] {
            state.entities.0.insert(
                EntityId(id),
                EntityState {
                    id: EntityId(id),
                    kind: EntityKind::Unit,
                    hostile: true,
                    health: Some((50, 50)),
                    level,
                    unit_flags: Some(0),
                    position: Some(pos(x, 0.)),
                    ..Default::default()
                },
            );
        }
        let remembered = [pos(31., 0.).point, pos(200., 0.).point];
        let (mut engine, _) = test_engine(Mission::quest(MissionId(1)), state);
        assert_eq!(
            engine.turn_in_danger(&remembered, 0),
            vec![pos(90., 0.).point, pos(140., 0.).point, pos(200., 0.).point]
        );
        let state = &mut engine.state.authoritative;
        let mut second = state.entities.0[&EntityId(2)].clone();
        second.id = EntityId(5);
        second.position = Some(pos(48., 0.));
        state.entities.0.insert(second.id, second);
        let danger = engine.turn_in_danger(&remembered, 0);
        assert!(danger.contains(&pos(30., 0.).point));
        assert!(danger.contains(&pos(48., 0.).point));
        let state = &mut engine.state.authoritative;
        state.entities.0.remove(&EntityId(5));
        state.entities.0.get_mut(&EntityId(1)).unwrap().health = Some((50, 100));
        assert!(
            engine
                .turn_in_danger(&remembered, 0)
                .contains(&pos(30., 0.).point)
        );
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
        let cleared = plan_alternate(&controller, start, destination, &attempt, &[], &|| false)
            .expect("use the normal route when the previous blocker is confirmed clear");
        assert_eq!(cleared.points(), direct.points());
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
        let (engine, mut proxy) =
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
        // Direct defense remains available while the interrupted route stops.
        assert_eq!(engine.tick_safety(&snapshot).await, None);
        assert!(engine.pending_movement.is_none());
        let WorkerToProxy::Action(stop) = proxy.try_recv().expect("turn-in stop") else {
            panic!("expected a scoped movement stop");
        };
        super::super::tests::settle_test_owned_stop(&mut engine, &stop).await;
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_safety(&snapshot).await, Some(true));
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
        assert!(engine.tick_safety(&snapshot).await.is_none());
        let WorkerToProxy::Action(stop) = proxy.try_recv().expect("escape stop") else {
            panic!("expected a scoped movement stop");
        };
        super::super::tests::settle_test_owned_stop(&mut engine, &stop).await;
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
