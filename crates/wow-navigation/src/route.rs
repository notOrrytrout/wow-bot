use serde::{Deserialize, Serialize};
use wow_domain::{Vec3, WorldPosition};
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Route {
    pub points: Vec<Vec3>,
    pub cost: f32,
}
impl Route {
    pub fn direct(from: Vec3, to: Vec3) -> Self {
        Self {
            points: vec![from, to],
            cost: from.distance(to),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum RouteDistanceBasis {
    #[serde(rename = "planar_yards")]
    Planar,
    #[serde(rename = "three_d_yards")]
    ThreeD,
}

/// Distances in world yards, with explicit horizontal and spatial bases.
/// A chord is not evidence of a walkable connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct RouteDistance {
    pub planar_yards: f32,
    pub three_d_yards: f32,
}

impl RouteDistance {
    pub fn between(from: Vec3, to: Vec3) -> Option<Self> {
        if !from.is_finite() || !to.is_finite() {
            return None;
        }
        let planar_yards = (from.x - to.x).hypot(from.y - to.y);
        let three_d_yards = from.distance(to);
        (planar_yards.is_finite() && three_d_yards.is_finite()).then_some(Self {
            planar_yards,
            three_d_yards,
        })
    }

    pub fn between_world(from: WorldPosition, to: WorldPosition) -> Option<Self> {
        if from.map != to.map {
            return None;
        }
        Self::between(from.point, to.point)
    }

    pub fn checked_sum(self, other: Self) -> Option<Self> {
        let planar_yards = self.planar_yards + other.planar_yards;
        let three_d_yards = self.three_d_yards + other.three_d_yards;
        (planar_yards.is_finite() && three_d_yards.is_finite()).then_some(Self {
            planar_yards,
            three_d_yards,
        })
    }

    pub fn polyline(points: &[Vec3]) -> Option<Self> {
        if points.is_empty() || !points[0].is_finite() {
            return None;
        }
        points.windows(2).try_fold(Self::default(), |sum, pair| {
            sum.checked_sum(Self::between(pair[0], pair[1])?)
        })
    }
}

/// Both the route and its comparison chord use the same actual plan endpoints.
/// Requested/observed connectors are separately identified, never treated as
/// verified path segments or actual travel.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct PlannedRouteMeasurements {
    pub measurement_origin: Vec3,
    pub requested_route_target: Vec3,
    pub actual_start: Vec3,
    pub actual_endpoint: Vec3,
    pub planned_polyline: RouteDistance,
    pub direct_plan_endpoints: RouteDistance,
    pub observed_origin_gap_unvalidated: RouteDistance,
    pub requested_target_gap_unvalidated: RouteDistance,
}

impl PlannedRouteMeasurements {
    pub fn measure(origin: Vec3, requested_target: Vec3, points: &[Vec3]) -> Option<Self> {
        let actual_start = *points.first()?;
        let actual_endpoint = *points.last()?;
        Some(Self {
            measurement_origin: origin,
            requested_route_target: requested_target,
            actual_start,
            actual_endpoint,
            planned_polyline: RouteDistance::polyline(points)?,
            direct_plan_endpoints: RouteDistance::between(actual_start, actual_endpoint)?,
            observed_origin_gap_unvalidated: RouteDistance::between(origin, actual_start)?,
            requested_target_gap_unvalidated: RouteDistance::between(
                actual_endpoint,
                requested_target,
            )?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct RemainingRouteEstimate {
    pub route_revision: u64,
    pub cursor_index: usize,
    pub active_waypoint: Vec3,
    pub planned_corridor_after_waypoint: RouteDistance,
    pub pose_to_waypoint_unvalidated: RouteDistance,
    pub remaining_path_estimate: RouteDistance,
}

/// Position projected locally onto an installed planned corridor. This is
/// route-coordinate evidence, not measured distance travelled or confirmation
/// that the player crossed a particular path segment.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct RouteArcPosition {
    pub route_revision: u64,
    pub cursor_index: usize,
    pub segment_index: usize,
    pub projected_point: Vec3,
    pub arc_from_plan_start_three_d_yards: f32,
    pub planar_offset_yards: f32,
    pub vertical_offset_yards: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteCorrectionOutcome {
    Unchanged,
    Rebased,
    Invalidated,
    NotCurrent,
}

/// Use the same slope penalty for polygon search and sampled ground legs.
/// This ranks alternatives only. The baked agent limits still govern traversal.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GroundCost {
    length: f32,
    weighted: f32,
}

impl GroundCost {
    pub fn segment(from: Vec3, to: Vec3) -> f32 {
        let run = (to.x - from.x).hypot(to.y - from.y).max(0.01);
        let degrees = ((to.z - from.z).abs() / run).atan().to_degrees();
        let excess = (degrees - 12.).max(0.);
        from.distance(to) * (1. + excess * excess * 0.02)
    }

    pub fn measure<T: Copy>(points: &[T], world: impl Fn(T) -> Vec3) -> Self {
        let mut cost = Self::default();
        for pair in points.windows(2) {
            let (a, b) = (world(pair[0]), world(pair[1]));
            cost.length += a.distance(b);
            cost.weighted += Self::segment(a, b);
        }
        cost
    }

    pub fn length(self) -> f32 {
        self.length
    }

    pub fn weighted(self) -> f32 {
        self.weighted
    }

    pub fn worth_comparing(self) -> bool {
        self.weighted > self.length * 1.05
    }

    /// Only give up a short connection for a meaningful improvement.
    pub fn prefers_detour(self, other: Self) -> bool {
        other.length <= self.length * 1.25 && other.weighted < self.weighted * 0.95
    }
}

/// Shared priority ordering for already safety-validated ground candidates.
/// Collision, slope, floor, risk, and integrity checks MUST run before scoring.
///
/// Priority order:
/// 1. Non-returning over returning through recent history/failures.
/// 2. Non-reversing over reversing recent direction of travel.
/// 3. Full/continuing routes over short partial prefixes (never let a short
///    prefix beat a complete route simply by stopping earlier).
/// 4. Meaningful forward progress toward the destination (plus gentler/shorter
///    weighted ground cost including the remaining unplanned chord).
/// 5. Deterministic tie-break by candidate order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GroundCandidateScore {
    pub returns_history: bool,
    pub reverses_travel: bool,
    pub is_partial_prefix: bool,
    pub forward_progress_yards: f32,
    pub remaining_yards: f32,
    pub ground_cost: GroundCost,
    pub tie_index: usize,
}

impl GroundCandidateScore {
    pub fn from_points(
        points: &[Vec3],
        origin: Vec3,
        destination: Vec3,
        is_partial_prefix: bool,
        returns_history: bool,
        reverses_travel: bool,
        tie_index: usize,
    ) -> Self {
        let end = points.last().copied().unwrap_or(origin);
        let origin_dist = origin.distance(destination);
        let remaining_yards = end.distance(destination);
        let forward_progress_yards = if origin_dist.is_finite() && remaining_yards.is_finite() {
            origin_dist - remaining_yards
        } else {
            f32::NEG_INFINITY
        };
        let ground_cost = GroundCost::measure(points, |p| p);
        Self {
            returns_history,
            reverses_travel,
            is_partial_prefix,
            forward_progress_yards,
            remaining_yards: if remaining_yards.is_finite() {
                remaining_yards
            } else {
                f32::INFINITY
            },
            ground_cost,
            tie_index,
        }
    }

    /// True when this candidate is preferred over `other` under the shared
    /// continuity and progress ordering.
    pub fn is_better_than(&self, other: &Self) -> bool {
        self.cmp_preference(other) == std::cmp::Ordering::Less
    }

    /// Ordering where `Ordering::Less` means strictly preferred.
    ///
    /// Every comparison level uses a pure per-candidate key (no pairwise
    /// epsilon threshold), so the ordering is strictly transitive and the
    /// winner among the same candidates cannot depend on arrival order.
    pub fn cmp_preference(&self, other: &Self) -> std::cmp::Ordering {
        let total = |score: &Self| {
            let value = score.ground_cost.weighted + score.remaining_yards;
            if value.is_finite() {
                value
            } else {
                f32::INFINITY
            }
        };
        let progress = |score: &Self| {
            if score.forward_progress_yards.is_finite() {
                score.forward_progress_yards
            } else {
                f32::NEG_INFINITY
            }
        };
        let length = |score: &Self| {
            if score.ground_cost.length.is_finite() {
                score.ground_cost.length
            } else {
                f32::INFINITY
            }
        };
        self.returns_history
            .cmp(&other.returns_history)
            .then_with(|| self.reverses_travel.cmp(&other.reverses_travel))
            .then_with(|| self.is_partial_prefix.cmp(&other.is_partial_prefix))
            .then_with(|| total(self).total_cmp(&total(other)))
            .then_with(|| progress(other).total_cmp(&progress(self)))
            .then_with(|| length(self).total_cmp(&length(other)))
            .then_with(|| self.tie_index.cmp(&other.tie_index))
    }

    /// True when a candidate is ideal enough to short-circuit further optional
    /// fallback probes: non-returning, non-reversing, and either a full route
    /// or a partial prefix making efficient forward progress toward the goal
    /// (avoiding long sideways detours that barely close distance).
    pub fn is_strong_forward(&self) -> bool {
        if self.returns_history || self.reverses_travel {
            return false;
        }
        if !self.is_partial_prefix {
            return true;
        }
        self.forward_progress_yards >= 0.5
            && self.ground_cost.length.is_finite()
            && self.forward_progress_yards >= self.ground_cost.length * 0.35
    }
}

/// Shared geometric check for whether the initial displacement of a candidate
/// route moves sharply opposite a prior heading vector `(dx, dy)`.
pub fn route_reverses_heading(points: &[Vec3], prior_delta_xy: (f32, f32)) -> bool {
    let (dx, dy) = prior_delta_xy;
    let prior_len = dx.hypot(dy);
    if !prior_len.is_finite() || prior_len <= 0. {
        return false;
    }
    let Some((&origin, rest)) = points.split_first() else {
        return false;
    };
    // Look past tiny sub-0.25 yd jitter samples so a micro-sidestep followed by
    // an immediate 180-degree reversal is still recognized as a reversal.
    let mut arc = 0.0_f32;
    let mut previous = origin;
    let mut first_nonzero = None;
    for &point in rest {
        let step = previous.distance(point);
        if !step.is_finite() {
            continue;
        }
        arc += step;
        previous = point;
        if arc > 0. && first_nonzero.is_none() {
            first_nonzero = Some(point);
        }
        if arc >= 0.25 {
            let ex = point.x - origin.x;
            let ey = point.y - origin.y;
            let elen = ex.hypot(ey);
            if elen > 0. && dx * ex + dy * ey < -0.65 * prior_len * elen {
                return true;
            }
            if arc >= 2.0 {
                return false;
            }
        }
    }
    if let Some(next) = first_nonzero {
        let ex = next.x - origin.x;
        let ey = next.y - origin.y;
        let elen = ex.hypot(ey);
        return elen > 0. && dx * ex + dy * ey < -0.65 * prior_len * elen;
    }
    false
}

#[test]
fn grade_preference_allows_a_longer_ramp_but_limits_extra_distance() {
    let start = Vec3::new(0., 0., 0.);
    let end = Vec3::new(10., 0., 4.);
    let direct = GroundCost::measure(&[start, end], |p| p);
    let ramp = |offset| GroundCost::measure(&[start, Vec3::new(5., offset, 2.), end], |p| p);
    let gentle = ramp(3.);
    assert!(gentle.length > direct.length);
    assert!(direct.prefers_detour(gentle));
    assert!(!gentle.prefers_detour(direct));
    let long = ramp(6.);
    assert!(long.weighted < direct.weighted);
    assert!(!direct.prefers_detour(long));
    assert!(!GroundCost::measure(&[start, Vec3::new(10., 0., 1.)], |p| p).worth_comparing());
}

#[test]
fn ground_candidate_score_prefers_forward_nonreversing_and_full_over_stub() {
    let origin = Vec3::new(0., 0., 0.);
    let goal = Vec3::new(100., 0., 0.);
    let reverse_stub = GroundCandidateScore::from_points(
        &[origin, Vec3::new(-1., 0., 0.)],
        origin,
        goal,
        true,
        false,
        true,
        0,
    );
    let forward_stub = GroundCandidateScore::from_points(
        &[origin, Vec3::new(4., 0., 0.)],
        origin,
        goal,
        true,
        false,
        false,
        1,
    );
    let returning_full = GroundCandidateScore::from_points(
        &[origin, Vec3::new(-2., 0., 0.), goal],
        origin,
        goal,
        false,
        true,
        false,
        2,
    );
    let full_route = GroundCandidateScore::from_points(
        &[origin, Vec3::new(50., 5., 0.), goal],
        origin,
        goal,
        false,
        false,
        false,
        3,
    );
    assert!(forward_stub.is_better_than(&reverse_stub));
    assert!(full_route.is_better_than(&forward_stub));
    assert!(full_route.is_better_than(&returning_full));
    assert!(forward_stub.is_better_than(&returning_full));
    assert!(full_route.is_strong_forward());
    assert!(forward_stub.is_strong_forward());
    assert!(!reverse_stub.is_strong_forward());

    // A partial prefix that walks 7.5 yd mostly sideways to gain only 0.4 yd
    // must NOT short-circuit further bypass probes as "strong forward".
    let sideways_stub = GroundCandidateScore::from_points(
        &[origin, Vec3::new(0.4, 7.5, 0.)],
        origin,
        goal,
        true,
        false,
        false,
        4,
    );
    assert!(!sideways_stub.is_strong_forward());
}

#[test]
fn route_reverses_heading_catches_micro_sidestep_before_reversal() {
    let origin = Vec3::new(0., 0., 0.);
    let points = [
        origin,
        Vec3::new(0., 0.1, 0.),
        Vec3::new(-0.8, 0.1, 0.),
    ];
    assert!(route_reverses_heading(&points, (1., 0.)));
    assert!(!route_reverses_heading(
        &[origin, Vec3::new(0.5, 0.5, 0.), Vec3::new(1.5, 0.2, 0.)],
        (1., 0.)
    ));
}

#[test]
fn ground_candidate_score_is_transitive_across_all_arrival_orders() {
    let candidate = |progress: f32, total: f32, tie_index: usize| {
        let remaining = 100. - progress;
        GroundCandidateScore {
            returns_history: false,
            reverses_travel: false,
            is_partial_prefix: true,
            forward_progress_yards: progress,
            remaining_yards: remaining,
            ground_cost: GroundCost {
                length: total - remaining,
                weighted: total - remaining,
            },
            tie_index,
        }
    };
    // Exact triple that cycled under the old 0.5 yd pairwise rule:
    // A beats B by total, B beats C by total, C beats A by >0.5 yd progress.
    let a = candidate(1.0, 100.0, 0);
    let b = candidate(1.4, 102.0, 1);
    let c = candidate(1.8, 104.0, 2);

    let items = [a, b, c];
    for x in items {
        for y in items {
            assert_eq!(x.cmp_preference(&y), y.cmp_preference(&x).reverse());
            for z in items {
                if x.cmp_preference(&y).is_lt() && y.cmp_preference(&z).is_lt() {
                    assert!(x.cmp_preference(&z).is_lt());
                }
            }
        }
    }

    // All 6 arrival permutations must select the exact same winner (A).
    for perm in [
        [a, b, c],
        [a, c, b],
        [b, a, c],
        [b, c, a],
        [c, a, b],
        [c, b, a],
    ] {
        let mut best = perm[0];
        for cand in &perm[1..] {
            if cand.is_better_than(&best) {
                best = *cand;
            }
        }
        assert_eq!(best.tie_index, 0);
    }
}
