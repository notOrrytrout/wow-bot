mod shortcuts;

use crate::{
    NavigationError, PlannedRouteMeasurements, RemainingRouteEstimate, RouteArcPosition,
    RouteCorrectionOutcome, RouteDistance, RouteDistanceBasis, TerrainSampler,
    detour::{
        LocalGeometrySample, LocalRouteAssessment, LocalVisionFrame, NavigationData, RouteSurface,
        SurfaceProbe, local_segment_points, local_vision_points, nearby_route_height,
    },
    vmap::StaticClearance,
};
use std::{
    path::Path,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;
use wow_domain::{ValidityStamp, Vec3, WorldPosition};

const MOVEMENTFLAG_DISABLE_GRAVITY: u32 = 0x0000_0400;
const MOVEMENTFLAG_CAN_FLY: u32 = 0x0100_0000;
const MOVEMENTFLAG_FLYING: u32 = 0x0200_0000;
const MAX_GROUND_VERTICAL_STEP: f32 = 3.5;
const ROUTE_DESTINATION_EPSILON: f32 = 2.5;
const INTERMEDIATE_WAYPOINT_RANGE: f32 = 0.65;
const ROUTE_LOOKAHEAD_DISTANCE: f32 = 4.5;
const ROUTE_LOOKAHEAD_MAX_ANGLE: f32 = 0.261_799_4; // 15 degrees
const LOCAL_VISION_MAX_AGE: std::time::Duration = std::time::Duration::from_millis(250);
const LOCAL_VISION_MAX_DROP_YARDS: f32 = 2.5;
pub const MAX_CONCURRENT_ROUTE_PLANS: usize = 1;
pub const ROUTE_PLANNING_DEADLINE: Duration = Duration::from_secs(12);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocomotionMode {
    Ground,
    Flight,
}

/// Source that is allowed to determine the execution step Z coordinate.
///
/// Terrain is suitable for unrouted outdoor grounding. Once Detour has
/// authorized a ground corridor, the navmesh surface owns vertical topology so
/// stacked floors, caves, bridges, and interiors cannot be flattened onto the
/// raw map height field. Flight preserves explicit 3-D movement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VerticalAuthority {
    Terrain,
    NavMesh,
    ThreeD,
}

impl LocomotionMode {
    /// Falling observations do not authorize a ground step. Explicit
    /// controlled flight remains subject to its separate 3D locomotion.
    pub fn blocks_ground_steps(self, flags: u32) -> bool {
        self == Self::Ground && wow_state::position::has_ground_falling_flag(flags)
    }

    pub fn from_server_flags(controlled_mover: bool, flags: u32) -> Self {
        if controlled_mover
            && flags & (MOVEMENTFLAG_DISABLE_GRAVITY | MOVEMENTFLAG_CAN_FLY | MOVEMENTFLAG_FLYING)
                != 0
        {
            Self::Flight
        } else {
            Self::Ground
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MovementStep {
    pub next: Vec3,
    /// Route surface and contact height at the final sampled XY.
    pub ground_heights: Option<(f32, f32)>,
    /// Legacy pre-step distance to the current step target (route waypoint),
    /// using that step's arrival metric. Not remaining route length or travel.
    pub remaining: f32,
    pub remaining_basis: RouteDistanceBasis,
    pub remaining_target: Vec3,
}

const GROUND_PREVIEW_HORIZON_YARDS: f32 = 10.0;
const GROUND_PREVIEW_MAX_STEPS: usize = 24;
const GROUND_ROLLING_PREVIEW_BUDGET: Duration = Duration::from_millis(35);
const ROOM_ARC_BINS: [f32; 2] = [2.5, 5.0];
const ROOM_SENSOR_BUDGET: Duration = Duration::from_millis(10);
const ROOM_PROBE_OFFSET_YARDS: f32 = 1.0;
const ROOM_SAMPLE_BIN_SPAN_YARDS: f32 = 1.0;

/// Local virtual sweeps, not movement authority. None means Unknown;
/// false requires positive static obstruction evidence.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct GroundRoomSample {
    pub checked_arc_yards: f32,
    pub left_clear: Option<bool>,
    pub right_clear: Option<bool>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize)]
pub struct GroundRoomEvidence {
    pub samples: [Option<GroundRoomSample>; 2],
}
impl GroundRoomEvidence {
    /// Only positive evidence at both matched arc bins and both sides.
    pub fn verified_bilateral_sites(self) -> Option<u8> {
        let mut sites = 0;
        for (bin, sample) in ROOM_ARC_BINS.into_iter().zip(self.samples) {
            let sample = sample?;
            if !sample.checked_arc_yards.is_finite()
                || !(bin..=bin + ROOM_SAMPLE_BIN_SPAN_YARDS).contains(&sample.checked_arc_yards)
            {
                return None;
            }
            let (left, right) = (sample.left_clear?, sample.right_clear?);
            if left && right {
                sites += 1;
            }
        }
        Some(sites)
    }
}
#[derive(Default)]
struct GroundPreviewOptions<'a> {
    budget: Option<Duration>,
    measure_room: bool,
    join_trace: Option<&'a mut GroundJoinTrace>,
}

struct GroundJoinTrace {
    last: [WorldPosition; 4],
    count: usize,
    all_positive: bool,
}
impl GroundJoinTrace {
    fn new(origin: WorldPosition) -> Self {
        Self {
            last: [origin; 4],
            count: 0,
            all_positive: true,
        }
    }
    fn record(&mut self, pose: WorldPosition, positive: bool) {
        self.count += 1;
        self.last[self.count % self.last.len()] = pose;
        self.all_positive &= positive;
    }
    fn anchor(&self) -> Option<(WorldPosition, usize)> {
        let ahead = self.count.saturating_sub(3);
        self.all_positive
            .then_some((self.last[ahead % self.last.len()], ahead))
    }
}
#[derive(Clone, Copy)]
struct GroundPreviewRequest {
    current: WorldPosition,
    maximum_step: f32,
    acceptable_range: f32,
    use_3d_arrival: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GroundPreviewCompletion {
    Horizon,
    Arrival,
    StepLimitPartial,
    BudgetPartial,
    Interrupted,
    Error,
}

/// Measured checked 3-D arc, not whole-route clearance or server movement.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct GroundPreviewMeasurement {
    pub checked_arc_yards: f32,
    pub checked_steps: usize,
    pub elapsed_micros: u64,
    pub completion: GroundPreviewCompletion,
    pub room: Option<GroundRoomEvidence>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GroundRoutePreviewFailure {
    pub error: NavigationError,
    pub static_obstruction: bool,
    pub measurement: Option<GroundPreviewMeasurement>,
    segment: Option<(WorldPosition, Vec3)>,
}

impl From<NavigationError> for GroundRoutePreviewFailure {
    fn from(error: NavigationError) -> Self {
        Self {
            error,
            static_obstruction: false,
            measurement: None,
            segment: None,
        }
    }
}

/// Scope for advisory obstruction memory. State revisions may advance while
/// the exact authoritative/operational pose and all authority fences remain.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GroundPreviewContext {
    pub stamp: ValidityStamp,
    pub character: u64,
}

impl GroundPreviewContext {
    fn matches(self, other: Self) -> bool {
        self.character == other.character
            && ValidityStamp {
                state: other.stamp.state,
                ..self.stamp
            } == other.stamp
    }
}

/// Exact current route request for optional static-obstruction joining.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GroundStaticJoinRequest {
    pub context: GroundPreviewContext,
    pub current: WorldPosition,
    pub destination: Vec3,
    pub maximum_step: f32,
    pub acceptable_range: f32,
    pub use_3d_arrival: bool,
}

/// Opaque proof of a positively blocked segment on the exact installed cursor.
/// The weak route identity prevents an independent lane from adopting it.
#[derive(Clone)]
pub struct GroundStaticJoinEvidence {
    scope: Weak<Mutex<Option<RouteCursor>>>,
    request: GroundStaticJoinRequest,
    revision: u64,
    index: usize,
    last_position: Vec3,
    anchor: WorldPosition,
    ahead: usize,
    segment: (WorldPosition, Vec3),
}

/// Contiguous positive steps, final checked pose, and actual arrival.
type StaticJoinPrefixProof = (Vec<(WorldPosition, Vec3)>, WorldPosition, bool);

const STATIC_JOIN_PREFERRED_STEPS: usize = 36;
// Optional comparison starts at the first mandatory proof, within the
// original hard deadline. Keep the existing ordinary comparison end margin.
const STATIC_JOIN_OPTIONAL_BUDGET: Duration = Duration::from_millis(350);
const STATIC_JOIN_FINAL_MARGIN: Duration = Duration::from_millis(350);

struct StaticJoinProofLimits<'a> {
    required: usize,
    preferred: usize,
    cancelled: &'a (dyn Fn() -> bool + Sync),
    optional_cutoff: &'a dyn Fn(usize) -> bool,
}

/// A checked discretionary joined plan, not an installed route or motion.
pub struct CheckedGroundStaticJoin {
    plan: PlannedRoute,
    via: Vec3,
    checked_steps: usize,
    checked_end: WorldPosition,
    arrived: bool,
    checked_segments: Vec<(WorldPosition, Vec3)>,
}
impl CheckedGroundStaticJoin {
    pub fn plan(&self) -> &PlannedRoute {
        &self.plan
    }
    pub fn into_plan(self) -> PlannedRoute {
        self.plan
    }
    pub fn via(&self) -> Vec3 {
        self.via
    }
    pub fn checked_steps(&self) -> usize {
        self.checked_steps
    }
    pub fn checked_end(&self) -> WorldPosition {
        self.checked_end
    }
    pub fn arrived(&self) -> bool {
        self.arrived
    }
    /// Actual bounded proof segments for the caller's current risk recheck.
    pub fn checked_segments(&self) -> &[(WorldPosition, Vec3)] {
        &self.checked_segments
    }
}

/// Exact positive static segment retained for a bounded advisory retry.
#[derive(Clone, Copy)]
pub struct GroundObstructionWitness {
    context: GroundPreviewContext,
    origin: WorldPosition,
    segment: (WorldPosition, Vec3),
    recorded_at: Instant,
}

/// One verified physical WMO departure to an ordinary connected MMAP floor.
/// It is not a navmesh route and never replaces missing route surface data.
#[derive(Clone, Copy, Debug)]
pub struct StructuralSupportDeparture {
    origin: WorldPosition,
    landing: Vec3,
    surface: RouteSurface,
}
impl StructuralSupportDeparture {
    pub fn landing(self) -> Vec3 {
        self.landing
    }
}

#[derive(Clone, Copy)]
struct RouteStepTarget {
    waypoint: Vec3,
    index: usize,
    final_waypoint: bool,
}

#[derive(Clone, Debug)]
struct RouteCursor {
    revision: u64,
    last_position: Vec3,
    map: u32,
    destination: Vec3,
    points: Vec<Vec3>,
    surfaces: Vec<Option<RouteSurface>>,
    index: usize,
    measurements: Option<PlannedRouteMeasurements>,
    remaining_distances: Arc<[Option<RouteDistance>]>,
}

impl RouteCursor {
    fn remaining_distances(points: &[Vec3]) -> Arc<[Option<RouteDistance>]> {
        let mut suffix = vec![None; points.len()];
        if points.last().is_some_and(|p| p.is_finite()) {
            suffix[points.len() - 1] = Some(RouteDistance::default());
            for index in (0..points.len().saturating_sub(1)).rev() {
                suffix[index] = RouteDistance::between(points[index], points[index + 1])
                    .and_then(|segment| segment.checked_sum(suffix[index + 1]?));
            }
        }
        suffix.into()
    }

    /// Bounded local projection around the actual cursor, including points
    /// behind a predicted lookahead. Reject ambiguous adjacent corridors or
    /// floors instead of snapping to globally nearest route points.
    fn project_arc(&self, current: WorldPosition) -> Option<RouteArcPosition> {
        if current.map != self.map
            || !current.point.is_finite()
            || self.last_position.distance(current.point) > ROUTE_LOOKAHEAD_DISTANCE
            || self.points.len() < 2
        {
            return None;
        }
        let total = self.remaining_distances.first()?.as_ref()?.three_d_yards;
        let start = self.index.saturating_sub(32);
        let end = self.index.saturating_add(32).min(self.points.len() - 2);
        if start > end {
            return None;
        }
        let mut candidates = Vec::new();
        for index in start..=end {
            let a = self.points[index];
            let b = self.points[index + 1];
            let dx = b.x - a.x;
            let dy = b.y - a.y;
            let run = dx.hypot(dy);
            if !run.is_finite() || run < 0.001 {
                continue;
            }
            let fraction = (((current.point.x - a.x) * dx + (current.point.y - a.y) * dy)
                / (run * run))
                .clamp(0., 1.);
            let projected_point = Vec3::new(
                a.x + dx * fraction,
                a.y + dy * fraction,
                a.z + (b.z - a.z) * fraction,
            );
            let planar_offset_yards =
                (current.point.x - projected_point.x).hypot(current.point.y - projected_point.y);
            let vertical_offset_yards = (current.point.z - projected_point.z).abs();
            if planar_offset_yards > INTERMEDIATE_WAYPOINT_RANGE
                || vertical_offset_yards > crate::vmap::FLOOR_MATCH_YARDS
            {
                continue;
            }
            let suffix = self.remaining_distances.get(index)?.as_ref()?.three_d_yards;
            let arc = (total - suffix + a.distance(b) * fraction).clamp(0., total);
            candidates.push(RouteArcPosition {
                route_revision: self.revision,
                cursor_index: self.index,
                segment_index: index,
                projected_point,
                arc_from_plan_start_three_d_yards: arc,
                planar_offset_yards,
                vertical_offset_yards,
            });
        }
        let best = *candidates.iter().min_by(|a, b| {
            a.planar_offset_yards
                .total_cmp(&b.planar_offset_yards)
                .then_with(|| a.vertical_offset_yards.total_cmp(&b.vertical_offset_yards))
                .then_with(|| a.segment_index.cmp(&b.segment_index))
        })?;
        // A nearby fold or parallel leg is not contiguous progress. Reject
        // competing floor-matched projections whose arc separation exceeds
        // their physical separation, even when one is a little closer.
        if candidates.iter().any(|other| {
            (other.vertical_offset_yards - best.vertical_offset_yards).abs() <= 0.25
                && (other.arc_from_plan_start_three_d_yards
                    - best.arc_from_plan_start_three_d_yards)
                    .abs()
                    > other.projected_point.distance(best.projected_point)
                        + INTERMEDIATE_WAYPOINT_RANGE
        }) {
            return None;
        }
        // Limit projection to the current contiguous corridor span, not
        // merely a spatially close branch located many route yards away.
        let cursor = self.index.min(self.points.len() - 1);
        let arc_at = |index: usize| {
            self.remaining_distances
                .get(index)?
                .as_ref()
                .map(|distance| total - distance.three_d_yards)
        };
        let min_arc = arc_at(cursor.saturating_sub(1))? - ROUTE_LOOKAHEAD_DISTANCE;
        let max_arc = arc_at(cursor)? + ROUTE_LOOKAHEAD_DISTANCE;
        (min_arc..=max_arc)
            .contains(&best.arc_from_plan_start_three_d_yards)
            .then_some(best)
    }

    fn matches(&self, current: WorldPosition, destination: Vec3) -> bool {
        self.map == current.map
            && self.destination.distance(destination) <= ROUTE_DESTINATION_EPSILON
            && self.index < self.points.len()
            && self.last_position.distance(current.point) <= ROUTE_LOOKAHEAD_DISTANCE
    }
}

/// A route computed off the lane thread and ready for installation.
#[derive(Clone, Debug)]
pub struct PlannedRoute {
    map: u32,
    destination: Vec3,
    points: Vec<Vec3>,
    surfaces: Vec<Option<RouteSurface>>,
    // An explicitly partial connector is not an arrival at destination.
    replan_at_end: bool,
    // Retain the checked execution corners rather than applying the ordinary
    // near-waypoint shortcut to the connector's collision proof.
    connector_prefix_len: usize,
}

fn route_length(points: &[[f32; 3]]) -> f32 {
    points.windows(2).fold(0.0, |length, pair| {
        let dx = pair[1][0] - pair[0][0];
        let dy = pair[1][1] - pair[0][1];
        let dz = pair[1][2] - pair[0][2];
        length + dx.hypot(dy).hypot(dz)
    })
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OrdinaryRouteCandidate {
    Direct,
    RoutineVia { side: usize, waypoint: Vec3 },
}

impl OrdinaryRouteCandidate {
    pub fn candidates(current: WorldPosition, destination: Vec3, straightness: f32) -> Vec<Self> {
        let mut candidates = vec![Self::Direct];
        let straightness = if straightness.is_finite() {
            straightness.clamp(0., 1.)
        } else {
            1.
        };
        if let Some(waypoints) = routine_route_waypoints(current.point, destination, straightness) {
            let side = ((current.point.x.to_bits() ^ destination.y.to_bits()) & 1) as usize;
            candidates.extend([side, 1 - side].map(|side| Self::RoutineVia {
                side,
                waypoint: waypoints[side],
            }));
        }
        candidates
    }

    /// Bounded intended extra length of a midpoint lateral variation on a
    /// straight chord. This is a preference allowance, not a route validity limit.
    pub fn variation_allowance(chord_3d: f32, straightness: f32) -> f32 {
        if !chord_3d.is_finite() || !straightness.is_finite() {
            return 0.;
        }
        let offset = routine_variation_offset(straightness.clamp(0., 1.));
        (2. * (chord_3d * 0.5).hypot(offset) - chord_3d).max(0.) + 0.01
    }
}

fn routine_variation_offset(straightness: f32) -> f32 {
    (1.0 - straightness) * 12.0
}

fn routine_route_waypoints(start: Vec3, destination: Vec3, straightness: f32) -> Option<[Vec3; 2]> {
    let dx = destination.x - start.x;
    let dy = destination.y - start.y;
    let distance = dx.hypot(dy);
    if !distance.is_finite() || distance < 20.0 || straightness >= 1.0 {
        return None;
    }
    let offset = routine_variation_offset(straightness);
    let normal = (-dy / distance, dx / distance);
    Some([-offset, offset].map(|offset| {
        Vec3::new(
            (start.x + destination.x) * 0.5 + normal.0 * offset,
            (start.y + destination.y) * 0.5 + normal.1 * offset,
            (start.z + destination.z) * 0.5,
        )
    }))
}

fn planned_route(
    map: u32,
    destination: Vec3,
    points: Vec<Vec3>,
    surfaces: Vec<Option<RouteSurface>>,
) -> Result<PlannedRoute, NavigationError> {
    if points.is_empty() {
        return Err(NavigationError::EmptyRoute);
    }
    Ok(PlannedRoute {
        map,
        destination,
        points,
        surfaces,
        replan_at_end: false,
        connector_prefix_len: 0,
    })
}

impl PlannedRoute {
    pub fn points(&self) -> &[Vec3] {
        &self.points
    }

    pub fn measurements(&self, origin: WorldPosition) -> Option<PlannedRouteMeasurements> {
        (origin.map == self.map)
            .then(|| {
                PlannedRouteMeasurements::measure(origin.point, self.destination, &self.points)
            })
            .flatten()
    }

    /// Refuse structurally invalid routes before they become movement work.
    /// Do not infer that a long detour or an indoor hairpin is invalid merely
    /// because it is not straight; only provable 3D backtracking is rejected.
    pub fn integrity_issue(&self) -> Option<&'static str> {
        if self.points.is_empty() || self.points.len() != self.surfaces.len() {
            return Some("route_shape_invalid");
        }
        if !self.destination.is_finite() || self.points.iter().any(|p| !p.is_finite()) {
            return Some("route_nonfinite");
        }
        let key = |p: Vec3| [p.x, p.y, p.z].map(|v| if v == 0. { 0 } else { v.to_bits() });
        let mut seen = std::collections::HashSet::new();
        let mut previous = None;
        let mut before_previous = None;
        for &point in &self.points {
            if previous == Some(point) {
                continue; // Adjacent duplicate samples are not loops.
            }
            if !seen.insert(key(point)) {
                return Some("route_revisits_point");
            }
            if let (Some(a), Some(b)) = (before_previous, previous)
                && exact_route_reversal(a, b, point)
            {
                return Some("route_retraces_segment");
            }
            before_previous = previous;
            previous = Some(point);
        }
        None
    }
}

fn exact_route_reversal(a: Vec3, b: Vec3, c: Vec3) -> bool {
    let delta = |from: Vec3, to: Vec3| {
        [
            f64::from(to.x) - f64::from(from.x),
            f64::from(to.y) - f64::from(from.y),
            f64::from(to.z) - f64::from(from.z),
        ]
    };
    let [ux, uy, uz] = delta(a, b);
    let [vx, vy, vz] = delta(b, c);
    ux * vx + uy * vy + uz * vz < 0.
        && uy * vz == uz * vy
        && uz * vx == ux * vz
        && ux * vy == uy * vx
}

fn static_join_step_repeats(checked: &[Vec3], next: Vec3) -> bool {
    checked.contains(&next)
        || checked.len() >= 2
            && exact_route_reversal(checked[checked.len() - 2], checked[checked.len() - 1], next)
}

#[derive(Clone)]
struct GeometryEvidence {
    recorded_at: Instant,
    map: u32,
    probes: Option<Vec<[f32; 3]>>,
    sample: Option<LocalGeometrySample>,
    assessment: Option<LocalRouteAssessment>,
    static_clearance: Option<StaticClearance>,
    static_blocker: Option<String>,
    shortened_for_static_obstruction: bool,
    ground_contact_failure: Option<GroundContactFailure>,
}

/// Classification of the most recent exact owned ground-step rejection.
/// Advisory vision cells do not supply this execution evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalGeometryFailureKind {
    StaticObstruction,
    GroundSupport,
    UnsafeGrade,
    Unknown,
    Stale,
    Unavailable,
}

#[derive(Clone, Copy, serde::Serialize)]
struct GroundContactFailure {
    observed_z: f32,
    destination: Vec3,
    sampled_floor_z: f32,
    vertical_delta_yards: f32,
    maximum_vertical_delta_yards: f32,
}

#[derive(Clone)]
pub struct MovementController {
    terrain: TerrainSampler,
    vmaps_dir: std::path::PathBuf,
    floors: Arc<Mutex<crate::vmap::FloorCache>>,
    maximum_step: f32,
    navigation: Option<Arc<NavigationData>>,
    geometry: Arc<Mutex<Option<GeometryEvidence>>>,
    route_revision: Arc<AtomicU64>,
    route: Arc<Mutex<Option<RouteCursor>>>,
    route_planning_slots: Arc<Semaphore>,
    recent_obstruction: Arc<Mutex<Option<GroundObstructionWitness>>>,
}

impl MovementController {
    pub fn new(terrain: TerrainSampler) -> Self {
        Self::with_navigation(terrain, None)
    }

    pub fn new_with_mmaps(
        terrain: TerrainSampler,
        mmaps_dir: impl AsRef<Path>,
    ) -> Result<Self, NavigationError> {
        let navigation = NavigationData::new(mmaps_dir.as_ref())
            .map_err(|_| NavigationError::MissingNavigationData)?;
        Ok(Self::with_navigation(terrain, Some(Arc::new(navigation))))
    }

    /// Explicit runtime asset roots for configured worker launches.
    pub fn new_with_mmaps_and_vmaps(
        terrain: TerrainSampler,
        mmaps_dir: impl AsRef<Path>,
        vmaps_dir: impl AsRef<Path>,
    ) -> Result<Self, NavigationError> {
        if !vmaps_dir.as_ref().is_dir() {
            return Err(NavigationError::MissingNavigationData);
        }
        let mut controller = Self::new_with_mmaps(terrain, mmaps_dir)?;
        controller.vmaps_dir = vmaps_dir.as_ref().to_path_buf();
        Ok(controller)
    }

    fn with_navigation(terrain: TerrainSampler, navigation: Option<Arc<NavigationData>>) -> Self {
        let vmaps_dir = terrain
            .maps_dir()
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("vmaps");
        Self {
            terrain,
            vmaps_dir,
            floors: Default::default(),
            maximum_step: 1.5,
            navigation,
            geometry: Arc::new(Mutex::new(None)),
            route_revision: Arc::new(AtomicU64::new(0)),
            route: Arc::new(Mutex::new(None)),
            route_planning_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_ROUTE_PLANS)),
            recent_obstruction: Default::default(),
        }
    }

    pub fn with_maximum_step(mut self, value: f32) -> Self {
        if value.is_finite() && value > 0.0 {
            self.maximum_step = value;
        }
        self
    }

    pub fn installed_route_revision(&self) -> Option<u64> {
        lock_recover(&self.route)
            .as_ref()
            .map(|route| route.revision)
    }

    pub fn route_snapshot(&self) -> Option<serde_json::Value> {
        let guard = lock_recover(&self.route);
        let route = guard.as_ref()?;
        let start = route.index.min(route.points.len());
        let end = (start + 128).min(route.points.len());
        Some(
            serde_json::json!({"map":route.map,"revision":route.revision,"destination":route.destination,"index":start,
            "point_count":route.points.len(),"waypoints":&route.points[start..end],"truncated":end<route.points.len(),"measurements":route.measurements}),
        )
    }

    /// Non-mutating estimate for a matching installed route and exact target.
    /// The connector from the current operational pose is NOT validated by
    /// reading the cursor; neither distance nor ETA implies arrival.
    pub fn remaining_route_estimate(
        &self,
        current: WorldPosition,
        destination: Vec3,
    ) -> Option<RemainingRouteEstimate> {
        let guard = lock_recover(&self.route);
        let route = guard.as_ref().filter(|route| {
            route.matches(current, destination) && route.destination == destination
        })?;
        let active_waypoint = *route.points.get(route.index)?;
        let corridor = *route.remaining_distances.get(route.index)?.as_ref()?;
        let connector = RouteDistance::between(current.point, active_waypoint)?;
        Some(RemainingRouteEstimate {
            route_revision: route.revision,
            cursor_index: route.index,
            active_waypoint,
            planned_corridor_after_waypoint: corridor,
            pose_to_waypoint_unvalidated: connector,
            remaining_path_estimate: connector.checked_sum(corridor)?,
        })
    }

    /// Read-only local arc projection for the exact installed route. Callers
    /// must separately fence authority and label position provenance.
    pub fn route_arc_position(
        &self,
        current: WorldPosition,
        destination: Vec3,
        revision: u64,
    ) -> Option<RouteArcPosition> {
        let guard = lock_recover(&self.route);
        let route = guard
            .as_ref()
            .filter(|route| route.revision == revision && route.destination == destination)?;
        route.project_arc(current)
    }

    /// Invalidate only the exact revision and target, even when a distant
    /// correction no longer passes the ordinary matching-position radius.
    pub fn invalidate_route_revision(&self, revision: u64, destination: Vec3) -> bool {
        let mut route = lock_recover(&self.route);
        if !route
            .as_ref()
            .is_some_and(|route| route.revision == revision && route.destination == destination)
        {
            return false;
        }
        *route = None;
        drop(route);
        *lock_recover(&self.geometry) = None;
        true
    }

    /// Rebase a contradicted cursor only from a unique local projection and
    /// an exact checked step using the same current assets. This does not send
    /// movement or establish arrival. No global nearest waypoint shortcut.
    pub fn rebase_route_after_correction(
        &self,
        current: WorldPosition,
        destination: Vec3,
        revision: u64,
        maximum_step: f32,
        acceptable_range: f32,
        use_3d_arrival: bool,
    ) -> RouteCorrectionOutcome {
        let route = lock_recover(&self.route)
            .as_ref()
            .filter(|route| route.revision == revision && route.destination == destination)
            .cloned();
        let Some(mut route) = route else {
            return RouteCorrectionOutcome::NotCurrent;
        };
        let invalidate = || {
            if self.invalidate_route_revision(revision, destination) {
                RouteCorrectionOutcome::Invalidated
            } else {
                RouteCorrectionOutcome::NotCurrent
            }
        };
        let Some(arc) = route.project_arc(current) else {
            return invalidate();
        };
        let next_index = arc.segment_index + 1;
        let previous_index = route.index;
        if next_index >= previous_index {
            return RouteCorrectionOutcome::Unchanged;
        }
        if !self.has_navigation_data() {
            return invalidate();
        }
        route.index = next_index;
        route.last_position = current.point;
        let probe = self.isolated_probe(maximum_step);
        *lock_recover(&probe.route) = Some(route.clone());
        if !matches!(
            probe.next_step_with_3d_arrival(
                current,
                destination,
                acceptable_range,
                LocomotionMode::Ground,
                use_3d_arrival
            ),
            Ok(Some(_))
        ) {
            return invalidate();
        }
        if probe.installed_route_revision() != Some(revision) {
            return invalidate();
        }
        let mut installed = lock_recover(&self.route);
        if !installed.as_ref().is_some_and(|route| {
            route.revision == revision
                && route.destination == destination
                && route.index == previous_index
        }) {
            return RouteCorrectionOutcome::NotCurrent;
        }
        *installed = Some(route);
        drop(installed);
        *lock_recover(&self.geometry) = None;
        RouteCorrectionOutcome::Rebased
    }

    /// Read current exact evidence, not an older vision frame or a prior
    /// corridor's failure. A caller may use this to choose recovery policy.
    pub fn local_geometry_failure(
        &self,
        current: WorldPosition,
    ) -> Option<LocalGeometryFailureKind> {
        let guard = lock_recover(&self.geometry);
        let evidence = guard.as_ref()?;
        let first = evidence.probes.as_ref()?.first()?;
        if evidence.map != current.map
            || evidence.recorded_at.elapsed() > LOCAL_VISION_MAX_AGE
            || *first != [current.point.x, current.point.y, current.point.z]
        {
            return None;
        }
        use LocalGeometryFailureKind as Failure;
        Some(match (evidence.assessment, evidence.static_clearance) {
            (Some(LocalRouteAssessment::Clear), Some(StaticClearance::Blocked)) => {
                Failure::StaticObstruction
            }
            (
                Some(LocalRouteAssessment::Clear),
                Some(StaticClearance::Clear | StaticClearance::Separating),
            ) => return None,
            (Some(LocalRouteAssessment::Blocked), _) => Failure::GroundSupport,
            (Some(LocalRouteAssessment::UnsafeDrop), _) => Failure::UnsafeGrade,
            (Some(LocalRouteAssessment::Stale), _) => Failure::Stale,
            (None, _) => Failure::Unavailable,
            _ => Failure::Unknown,
        })
    }

    pub fn geometry_snapshot(&self) -> Option<serde_json::Value> {
        let evidence = lock_recover(&self.geometry).clone()?;
        let samples = evidence.sample.as_ref().map(|sample| {
            sample
                .points
                .iter()
                .map(|point| {
                    serde_json::json!({
                        "available": point.available,
                        "height": point.height,
                        "tile": point.tile,
                        "polygon": point.polygon,
                    })
                })
                .collect::<Vec<_>>()
        });
        use LocalRouteAssessment::*;
        let code = match evidence.assessment {
            Some(Clear) => "clear",
            Some(Blocked) => "blocked",
            Some(UnsafeDrop) => "unsafe_drop",
            Some(Unknown) => "unknown",
            Some(Stale) => "stale",
            None if evidence.ground_contact_failure.is_some() => "floor_discontinuity",
            None => "unavailable",
        };
        Some(serde_json::json!({
            "map":evidence.map, "probes":evidence.probes, "samples":samples,
            "coverage":"sampled_navmesh_support_only",
            "static_clearance":evidence.static_clearance.unwrap_or(StaticClearance::Unknown),
            "static_blocker":evidence.static_blocker,
            "shortened_for_static_obstruction":evidence.shortened_for_static_obstruction,
            "dynamic_observations":"not_assessed",
            "assessment":code, "record_age_ms":evidence.recorded_at.elapsed().as_millis(),
            "ground_contact_failure":evidence.ground_contact_failure,
        }))
    }

    /// Check a bounded batch of local recovery goals without changing the
    /// installed route or its exact-step evidence. The caller owns admission,
    /// cancellation, risk and subsequent execution.
    pub fn plan_short_obstruction_recovery(
        &self,
        current: WorldPosition,
        heading: f32,
        cancelled: &(dyn Fn() -> bool + Sync),
        allowed: impl Fn(&PlannedRoute, Vec3) -> bool,
    ) -> Result<Option<(Vec3, PlannedRoute)>, NavigationError> {
        if !current.point.is_finite() || !heading.is_finite() {
            return Err(NavigationError::InvalidCoordinate);
        }
        let started = Instant::now();
        let stopped = || cancelled() || started.elapsed() >= Duration::from_millis(350);
        let probe = self.isolated_probe(0.7);
        let mut separating = None;
        for distance in [0.7, 1.0] {
            for index in [0, 1, 7, 2, 6, 3, 5, 4] {
                if cancelled() {
                    return Err(NavigationError::RoutePlanningCancelled);
                }
                if stopped() {
                    return Ok(separating);
                }
                let angle = heading + index as f32 * std::f32::consts::FRAC_PI_4;
                let point = Vec3::new(
                    current.point.x + angle.cos() * distance,
                    current.point.y + angle.sin() * distance,
                    current.point.z,
                );
                let Ok(projected) = probe
                    .project_grounded_waypoint_until(WorldPosition { point, ..current }, &stopped)
                else {
                    continue;
                };
                let goal = projected.point;
                if (goal.x - point.x).hypot(goal.y - point.y) > 0.25
                    || (goal.z - current.point.z).abs() > crate::vmap::FLOOR_MATCH_YARDS
                {
                    continue;
                }
                let Ok(plan) = probe.plan_route_cancellable(current, goal, &stopped) else {
                    continue;
                };
                if plan.integrity_issue().is_some()
                    || plan
                        .points()
                        .windows(2)
                        .map(|p| (p[1].x - p[0].x).hypot(p[1].y - p[0].y))
                        .sum::<f32>()
                        > distance + 0.35
                {
                    continue;
                }
                probe.install_route(plan.clone(), current.point);
                let Ok(Some(step)) = probe.next_step(current, goal, 0.05, LocomotionMode::Ground)
                else {
                    continue;
                };
                if (step.next.x - current.point.x).hypot(step.next.y - current.point.y) < 0.15
                    || !allowed(&plan, step.next)
                {
                    continue;
                }
                if cancelled() {
                    return Err(NavigationError::RoutePlanningCancelled);
                }
                if stopped() {
                    return Ok(separating);
                }
                let evidence = lock_recover(&probe.geometry);
                match evidence.as_ref().and_then(|e| e.static_clearance) {
                    Some(StaticClearance::Clear) => return Ok(Some((goal, plan))),
                    Some(StaticClearance::Separating) if separating.is_none() => {
                        separating = Some((goal, plan))
                    }
                    _ => {}
                }
            }
        }
        if cancelled() {
            return Err(NavigationError::RoutePlanningCancelled);
        }
        Ok(separating)
    }

    fn isolated_probe(&self, maximum_step: f32) -> Self {
        // Share immutable assets/caches, never the installed route or evidence.
        let mut probe = self.clone().with_maximum_step(maximum_step);
        probe.route = Default::default();
        probe.route_revision = Default::default();
        probe.geometry = Default::default();
        probe
    }

    /// Preview a bounded checked route arc, not a chord or clearance radius.
    /// The worker's original cancellation/deadline remains authoritative.
    pub fn preview_ground_route_prefix(
        &self,
        plan: &PlannedRoute,
        current: WorldPosition,
        maximum_step: f32,
        acceptable_range: f32,
        use_3d_arrival: bool,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<GroundPreviewMeasurement, GroundRoutePreviewFailure> {
        self.preview_plan_prefix(
            plan,
            GroundPreviewRequest {
                current,
                maximum_step,
                acceptable_range,
                use_3d_arrival,
            },
            false,
            cancelled,
        )
    }
    /// Ordinary candidate planning only: advisory side-room evidence from
    /// the same checked prefix, never a separate route or live motion.
    pub fn preview_ground_route_prefix_with_room(
        &self,
        plan: &PlannedRoute,
        current: WorldPosition,
        maximum_step: f32,
        acceptable_range: f32,
        use_3d_arrival: bool,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<GroundPreviewMeasurement, GroundRoutePreviewFailure> {
        self.preview_plan_prefix(
            plan,
            GroundPreviewRequest {
                current,
                maximum_step,
                acceptable_range,
                use_3d_arrival,
            },
            true,
            cancelled,
        )
    }
    fn preview_plan_prefix(
        &self,
        plan: &PlannedRoute,
        request: GroundPreviewRequest,
        measure_room: bool,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<GroundPreviewMeasurement, GroundRoutePreviewFailure> {
        if !self.has_navigation_data() {
            return Err(NavigationError::MissingNavigationData.into());
        }
        let probe = self.isolated_probe(request.maximum_step);
        probe.install_route(plan.clone(), request.current.point);
        probe.preview_installed_prefix(
            request.current,
            plan.destination,
            request.acceptable_range,
            request.use_3d_arrival,
            GroundPreviewOptions {
                measure_room,
                ..Default::default()
            },
            cancelled,
        )
    }

    /// Rolling lookahead starts at a copy of the actual installed cursor,
    /// never the first waypoint. A partial budget result is not clearance.
    /// The caller still performs the ordinary checked execution step.
    pub fn preview_current_ground_prefix(
        &self,
        current: WorldPosition,
        destination: Vec3,
        maximum_step: f32,
        acceptable_range: f32,
        use_3d_arrival: bool,
    ) -> Result<GroundPreviewMeasurement, GroundRoutePreviewFailure> {
        self.preview_current_prefix_with_join_trace(
            GroundPreviewRequest {
                current,
                maximum_step,
                acceptable_range,
                use_3d_arrival,
            },
            destination,
            None,
        )
        .0
    }

    /// Same rolling preview and limits, with optional exact static join evidence.
    pub fn preview_current_ground_prefix_for_static_join(
        &self,
        request: GroundStaticJoinRequest,
    ) -> (
        Result<GroundPreviewMeasurement, GroundRoutePreviewFailure>,
        Option<GroundStaticJoinEvidence>,
    ) {
        self.preview_current_prefix_with_join_trace(
            GroundPreviewRequest {
                current: request.current,
                maximum_step: request.maximum_step,
                acceptable_range: request.acceptable_range,
                use_3d_arrival: request.use_3d_arrival,
            },
            request.destination,
            Some(request),
        )
    }

    fn preview_current_prefix_with_join_trace(
        &self,
        request: GroundPreviewRequest,
        destination: Vec3,
        join: Option<GroundStaticJoinRequest>,
    ) -> (
        Result<GroundPreviewMeasurement, GroundRoutePreviewFailure>,
        Option<GroundStaticJoinEvidence>,
    ) {
        let Some(route) = lock_recover(&self.route)
            .as_ref()
            .filter(|route| route.matches(request.current, destination))
            .cloned()
        else {
            return (Err(NavigationError::RouteCursorMissing.into()), None);
        };
        let (revision, index, last_position) = (route.revision, route.index, route.last_position);
        let exact_destination = route.destination == destination;
        let probe = self.isolated_probe(request.maximum_step);
        *lock_recover(&probe.route) = Some(route);
        let mut trace = GroundJoinTrace::new(request.current);
        let measured = probe.preview_installed_prefix(
            request.current,
            destination,
            request.acceptable_range,
            request.use_3d_arrival,
            GroundPreviewOptions {
                budget: Some(GROUND_ROLLING_PREVIEW_BUDGET),
                measure_room: false,
                join_trace: join.as_ref().map(|_| &mut trace),
            },
            &|| false,
        );
        let evidence = join.and_then(|request| {
            let failure = measured.as_ref().err()?;
            let segment = failure.segment.filter(|_| {
                failure.static_obstruction && failure.error == NavigationError::LocalGeometryBlocked
            })?;
            let (anchor, ahead) = trace.anchor()?;
            if !exact_destination
                || !request.maximum_step.is_finite()
                || request.maximum_step <= 0.
                || !request.acceptable_range.is_finite()
                || request.acceptable_range < 0.
                || !failure
                    .measurement
                    .is_some_and(|m| m.checked_steps == trace.count)
            {
                return None;
            }
            let evidence = GroundStaticJoinEvidence {
                scope: Arc::downgrade(&self.route),
                request,
                revision,
                index,
                last_position,
                anchor,
                ahead,
                segment,
            };
            self.static_join_scope_matches(&evidence, request)
                .then_some(evidence)
        });
        (measured, evidence)
    }

    fn static_join_scope_matches(
        &self,
        evidence: &GroundStaticJoinEvidence,
        request: GroundStaticJoinRequest,
    ) -> bool {
        let original = evidence.request;
        original.context.matches(request.context)
            && GroundStaticJoinRequest {
                context: request.context,
                ..original
            } == request
            && evidence
                .scope
                .upgrade()
                .is_some_and(|scope| Arc::ptr_eq(&scope, &self.route))
            && evidence.anchor.map == request.current.map
            && evidence.ahead <= GROUND_PREVIEW_MAX_STEPS
            && evidence.segment.0.map == request.current.map
            && evidence.segment.1.is_finite()
            && lock_recover(&self.route).as_ref().is_some_and(|route| {
                route.revision == evidence.revision
                    && route.index == evidence.index
                    && route.last_position == evidence.last_position
                    && route.map == request.current.map
                    && route.destination == request.destination
            })
    }

    /// Check that an off-lane candidate's source obstruction and installed
    /// cursor are still exact. This does not install or advance a route.
    pub fn static_join_evidence_is_current(
        &self,
        request: GroundStaticJoinRequest,
        evidence: &GroundStaticJoinEvidence,
    ) -> bool {
        self.static_join_scope_matches(evidence, request)
            && self.static_segment_still_blocked(evidence.segment, request.maximum_step)
            && self.static_join_scope_matches(evidence, request)
    }

    /// Check at most sixteen local via candidates from the actual current
    /// origin. One full-route planning budget and caller cancellation fence
    /// cover the complete batch. The original route remains installed.
    /// The caller checks the proposed plan (None) and each exact checked
    /// segment (Some), including any mission-specific risk constraints.
    pub fn plan_static_obstruction_join(
        &self,
        request: GroundStaticJoinRequest,
        evidence: &GroundStaticJoinEvidence,
        cancelled: &(dyn Fn() -> bool + Sync),
        allowed: impl Fn(&PlannedRoute, Option<(WorldPosition, Vec3)>) -> bool,
    ) -> Result<Option<CheckedGroundStaticJoin>, NavigationError> {
        self.plan_static_join_with_optional_cutoff(request, evidence, cancelled, &|| false, allowed)
    }

    fn plan_static_join_with_optional_cutoff(
        &self,
        request: GroundStaticJoinRequest,
        evidence: &GroundStaticJoinEvidence,
        cancelled: &(dyn Fn() -> bool + Sync),
        additional_optional_cutoff: &(dyn Fn() -> bool + Sync),
        allowed: impl Fn(&PlannedRoute, Option<(WorldPosition, Vec3)>) -> bool,
    ) -> Result<Option<CheckedGroundStaticJoin>, NavigationError> {
        if cancelled() {
            return Err(NavigationError::RoutePlanningCancelled);
        }
        if !self.static_join_scope_matches(evidence, request) {
            return Ok(None);
        }
        let batch_started = Instant::now();
        within_route_planning_budget(cancelled, batch_started, |batch_cancelled| {
            if !self.static_segment_still_blocked(evidence.segment, request.maximum_step) {
                return Ok(None);
            }
            let required = evidence.ahead + 18;
            let preferred = required.max(STATIC_JOIN_PREFERRED_STEPS);
            let optional_started = OnceLock::<Instant>::new();
            let optional_expired = || {
                additional_optional_cutoff()
                    || batch_started.elapsed()
                        >= ROUTE_PLANNING_DEADLINE.saturating_sub(STATIC_JOIN_FINAL_MARGIN)
                    || optional_started
                        .get()
                        .is_some_and(|start| start.elapsed() >= STATIC_JOIN_OPTIONAL_BUDGET)
            };
            let mut selected: Option<CheckedGroundStaticJoin> = None;
            for index in 0..16 {
                if batch_cancelled() {
                    return Err(NavigationError::RoutePlanningCancelled);
                }
                if !self.static_join_scope_matches(evidence, request) {
                    return Ok(None);
                }
                let comparing = selected.is_some();
                if comparing && optional_expired() {
                    break;
                }
                let candidate_cancelled = || batch_cancelled() || (comparing && optional_expired());
                let angle = index as f32 * std::f32::consts::TAU / 16.;
                let anchor = evidence.anchor;
                let requested = Vec3::new(
                    anchor.point.x + 3. * angle.cos(),
                    anchor.point.y + 3. * angle.sin(),
                    anchor.point.z,
                );
                let Ok(projected) = self.project_grounded_waypoint_until(
                    WorldPosition {
                        point: requested,
                        ..anchor
                    },
                    &candidate_cancelled,
                ) else {
                    continue;
                };
                let via = projected.point;
                if (via.x - requested.x).hypot(via.y - requested.y) > 0.25
                    || (via.z - anchor.point.z).abs() > crate::vmap::FLOOR_MATCH_YARDS
                {
                    continue;
                }
                let Ok(plan) = self.plan_ground_route_via(
                    request.current,
                    via,
                    request.destination,
                    &candidate_cancelled,
                ) else {
                    continue;
                };
                if candidate_cancelled()
                    || plan.destination != request.destination
                    || plan.integrity_issue().is_some()
                    || !allowed(&plan, None)
                {
                    continue;
                }
                let optional_cutoff = |checked: usize| {
                    if checked >= required {
                        optional_started.get_or_init(Instant::now);
                        optional_expired()
                    } else {
                        comparing && optional_expired()
                    }
                };
                let Some((checked_segments, checked_end, arrived)) = self.prove_static_join_prefix(
                    &plan,
                    request,
                    StaticJoinProofLimits {
                        required,
                        preferred,
                        cancelled: batch_cancelled,
                        optional_cutoff: &optional_cutoff,
                    },
                    &allowed,
                ) else {
                    continue;
                };
                if batch_cancelled() {
                    return Err(NavigationError::RoutePlanningCancelled);
                }
                if !self.static_join_scope_matches(evidence, request) {
                    return Ok(None);
                }
                let checked_steps = checked_segments.len();
                // Preserve the first mandatory proof if optional evidence
                // is unavailable. Equal counts retain deterministic ring order.
                if arrived
                    || selected
                        .as_ref()
                        .is_none_or(|prior| checked_steps > prior.checked_steps)
                {
                    selected = Some(CheckedGroundStaticJoin {
                        plan,
                        via,
                        checked_steps,
                        checked_end,
                        arrived,
                        checked_segments,
                    });
                }
                if arrived || checked_steps >= preferred {
                    break;
                }
            }
            if batch_cancelled() {
                return Err(NavigationError::RoutePlanningCancelled);
            }
            let Some(selected) = selected else {
                return Ok(None);
            };
            // Recheck the final incumbent's exact current risk and original
            // static witness even when optional comparison was incomplete.
            // The outer hard budget still rejects a late result.
            if !allowed(&selected.plan, None)
                || selected.checked_segments.iter().any(|&(from, next)| {
                    batch_cancelled() || !allowed(&selected.plan, Some((from, next)))
                })
                || !self.static_join_evidence_is_current(request, evidence)
            {
                return Ok(None);
            }
            Ok(Some(selected))
        })
    }

    /// Check beyond the ordinary ten-yard preview. A small sideways
    /// diversion can turn straight back into the same obstacle.
    pub fn checked_bypass_prefix(
        &self,
        plan: &PlannedRoute,
        request: GroundStaticJoinRequest,
        cancelled: &(dyn Fn() -> bool + Sync),
        allowed: impl Fn(WorldPosition, Vec3) -> bool,
    ) -> bool {
        let steps = shortcuts::bypass_steps(&plan.points, request.maximum_step);
        self.prove_static_join_prefix(
            plan,
            request,
            StaticJoinProofLimits {
                required: steps,
                preferred: steps,
                cancelled,
                optional_cutoff: &|_| false,
            },
            &|_, step| step.is_none_or(|(from, next)| allowed(from, next)),
        )
        .is_some()
    }

    fn prove_static_join_prefix(
        &self,
        plan: &PlannedRoute,
        request: GroundStaticJoinRequest,
        limits: StaticJoinProofLimits<'_>,
        allowed: &impl Fn(&PlannedRoute, Option<(WorldPosition, Vec3)>) -> bool,
    ) -> Option<StaticJoinPrefixProof> {
        let probe = self.isolated_probe(request.maximum_step);
        probe.install_route(plan.clone(), request.current.point);
        let mut pose = request.current;
        let mut points = Vec::with_capacity(limits.preferred + 1);
        let mut segments = Vec::with_capacity(limits.preferred);
        points.push(pose.point);
        for _ in 0..limits.preferred {
            if (limits.cancelled)() {
                return None;
            }
            if (limits.optional_cutoff)(segments.len()) {
                break;
            }
            let result = probe.next_step_with_3d_arrival(
                pose,
                request.destination,
                request.acceptable_range,
                LocomotionMode::Ground,
                request.use_3d_arrival,
            );
            if (limits.cancelled)() {
                return None;
            }
            if (limits.optional_cutoff)(segments.len()) {
                break;
            }
            let Ok(result) = result else {
                // Unavailable optional geometry is not positive evidence,
                // but does not erase an already checked mandatory prefix.
                break;
            };
            let Some(step) = result else {
                let distance = if request.use_3d_arrival {
                    pose.point.distance(request.destination)
                } else {
                    (pose.point.x - request.destination.x)
                        .hypot(pose.point.y - request.destination.y)
                };
                return (!segments.is_empty() && distance <= request.acceptable_range)
                    .then_some((segments, pose, true));
            };
            if static_join_step_repeats(&points, step.next) {
                return None;
            }
            if !probe.positively_checked_ground_step(pose, step.next) {
                break;
            }
            // Unlike unavailable geometry, explicit risk denial invalidates
            // the candidate even beyond its mandatory prefix.
            if !allowed(plan, Some((pose, step.next))) {
                return None;
            }
            points.push(step.next);
            segments.push((pose, step.next));
            pose.point = step.next;
        }
        (!(limits.cancelled)() && segments.len() >= limits.required)
            .then_some((segments, pose, false))
    }

    fn preview_installed_prefix(
        &self,
        current: WorldPosition,
        destination: Vec3,
        acceptable_range: f32,
        use_3d_arrival: bool,
        mut options: GroundPreviewOptions<'_>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<GroundPreviewMeasurement, GroundRoutePreviewFailure> {
        let started = Instant::now();
        let mut pose = current;
        let mut distance = 0.0;
        let mut checked_steps = 0;
        let mut room = options.measure_room.then(GroundRoomEvidence::default);
        let mut room_started = None;
        let mut next_room_bin = 0;
        let measure = |distance, checked_steps, completion, room| GroundPreviewMeasurement {
            checked_arc_yards: distance,
            checked_steps,
            elapsed_micros: started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64,
            completion,
            room,
        };
        for _ in 0..GROUND_PREVIEW_MAX_STEPS {
            if cancelled() {
                let mut failure =
                    GroundRoutePreviewFailure::from(NavigationError::RoutePlanningCancelled);
                failure.measurement = Some(measure(
                    distance,
                    checked_steps,
                    GroundPreviewCompletion::Interrupted,
                    room,
                ));
                return Err(failure);
            }
            if options
                .budget
                .is_some_and(|limit| started.elapsed() >= limit)
            {
                return Ok(measure(
                    distance,
                    checked_steps,
                    GroundPreviewCompletion::BudgetPartial,
                    room,
                ));
            }
            let result = self.next_step_with_3d_arrival(
                pose,
                destination,
                acceptable_range,
                LocomotionMode::Ground,
                use_3d_arrival,
            );
            if cancelled() {
                let mut failure =
                    GroundRoutePreviewFailure::from(NavigationError::RoutePlanningCancelled);
                failure.measurement = Some(measure(
                    distance,
                    checked_steps,
                    GroundPreviewCompletion::Interrupted,
                    room,
                ));
                return Err(failure);
            }
            if options
                .budget
                .is_some_and(|limit| started.elapsed() >= limit)
            {
                return Ok(measure(
                    distance,
                    checked_steps,
                    GroundPreviewCompletion::BudgetPartial,
                    room,
                ));
            }
            let Some(step) = result.map_err(|error| {
                let static_obstruction = error == NavigationError::LocalGeometryBlocked
                    && self.local_geometry_failure(pose)
                        == Some(LocalGeometryFailureKind::StaticObstruction);
                let segment = static_obstruction
                    .then(|| {
                        lock_recover(&self.geometry)
                            .as_ref()?
                            .probes
                            .as_ref()?
                            .last()
                            .copied()
                            .map(|[x, y, z]| (pose, Vec3::new(x, y, z)))
                    })
                    .flatten();
                GroundRoutePreviewFailure {
                    static_obstruction,
                    segment,
                    error,
                    measurement: Some(measure(
                        distance,
                        checked_steps,
                        GroundPreviewCompletion::Error,
                        room,
                    )),
                }
            })?
            else {
                return Ok(measure(
                    distance,
                    checked_steps,
                    GroundPreviewCompletion::Arrival,
                    room,
                ));
            };
            distance += pose.point.distance(step.next);
            checked_steps += 1;
            let direction = Vec3::new(
                step.next.x - pose.point.x,
                step.next.y - pose.point.y,
                step.next.z - pose.point.z,
            );
            if let Some(trace) = options.join_trace.as_mut() {
                trace.record(
                    WorldPosition {
                        point: step.next,
                        ..pose
                    },
                    self.positively_checked_ground_step(pose, step.next),
                );
            }
            pose.point = step.next;
            if let Some(room) = room.as_mut()
                && let Some(&bin) = ROOM_ARC_BINS.get(next_room_bin)
                && distance >= bin
            {
                // Only actual checked endpoints, not interpolation or the
                // same endpoint for different bins. Missing bins stay Unknown.
                let index = next_room_bin;
                next_room_bin += 1;
                if distance <= bin + ROOM_SAMPLE_BIN_SPAN_YARDS
                    && lock_recover(&self.geometry)
                        .as_ref()
                        .is_some_and(|e| e.static_clearance == Some(StaticClearance::Clear))
                {
                    let started = *room_started.get_or_insert_with(Instant::now);
                    let sensor_cancelled =
                        || cancelled() || started.elapsed() >= ROOM_SENSOR_BUDGET;
                    let left_clear = self.measured_room_side(
                        pose,
                        direction,
                        ROOM_PROBE_OFFSET_YARDS,
                        &sensor_cancelled,
                    );
                    let right_clear = self.measured_room_side(
                        pose,
                        direction,
                        -ROOM_PROBE_OFFSET_YARDS,
                        &sensor_cancelled,
                    );
                    room.samples[index] = Some(GroundRoomSample {
                        checked_arc_yards: distance,
                        left_clear,
                        right_clear,
                    });
                }
            }
            if cancelled() {
                let mut failure =
                    GroundRoutePreviewFailure::from(NavigationError::RoutePlanningCancelled);
                failure.measurement = Some(measure(
                    distance,
                    checked_steps,
                    GroundPreviewCompletion::Interrupted,
                    room,
                ));
                return Err(failure);
            }
            // Keep the real last checked step, even if it slightly exceeds
            // the target horizon. Report the actual checked arc.
            if distance >= GROUND_PREVIEW_HORIZON_YARDS {
                return Ok(measure(
                    distance,
                    checked_steps,
                    GroundPreviewCompletion::Horizon,
                    room,
                ));
            }
        }
        Ok(measure(
            distance,
            checked_steps,
            GroundPreviewCompletion::StepLimitPartial,
            room,
        ))
    }

    // Advisory side sensor. Unknown projection, actual support, floor,
    // grade or static coverage is not a positive Clear/Blocked observation.
    fn measured_room_side(
        &self,
        pose: WorldPosition,
        direction: Vec3,
        side: f32,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Option<bool> {
        let run = direction.x.hypot(direction.y);
        if run < 0.05 || cancelled() {
            return None;
        }
        let desired = WorldPosition {
            point: Vec3::new(
                pose.point.x - direction.y / run * side,
                pose.point.y + direction.x / run * side,
                pose.point.z,
            ),
            ..pose
        };
        let probe = self.isolated_probe(0.7);
        let projected = probe
            .project_grounded_waypoint_until(desired, cancelled)
            .ok()?;
        if (projected.point.x - desired.point.x).hypot(projected.point.y - desired.point.y) > 0.25 {
            return None;
        }
        let nav = probe.navigation.as_ref()?;
        let points = [
            [pose.point.x, pose.point.y, pose.point.z],
            [projected.point.x, projected.point.y, projected.point.z],
        ];
        let surfaces = nav
            .route_surfaces_cancellable(pose.map, &points, cancelled)
            .ok()?;
        if surfaces
            .iter()
            .any(|surface| surface.is_none_or(|s| s.kind != crate::detour::SurfaceKind::Ground))
        {
            return None;
        }
        let agent = nav.ground_agent(pose.map, &points)?;
        let physical_height = lock_recover(&probe.floors)
            .support_height(&probe.vmaps_dir, pose.map, projected.point, agent)
            .or_else(|| {
                probe
                    .terrain
                    .ground_height(pose.map, projected.point.x, projected.point.y)
                    .ok()
                    .filter(|height| {
                        (height - projected.point.z).abs() <= crate::vmap::FLOOR_MATCH_YARDS
                    })
            })?;
        if (physical_height - pose.point.z).abs() > crate::vmap::FLOOR_MATCH_YARDS {
            return None;
        }
        let endpoint = Vec3 {
            z: physical_height,
            ..projected.point
        };
        if cancelled() || !agent.supports_grade(pose.point, endpoint) {
            return None;
        }
        let actual = probe.validate_local_geometry(
            nav,
            pose,
            MovementStep {
                next: endpoint,
                ground_heights: None,
                remaining: pose.point.distance(endpoint),
                remaining_basis: RouteDistanceBasis::ThreeD,
                remaining_target: endpoint,
            },
        );
        if cancelled() {
            return None;
        }
        match (
            actual,
            lock_recover(&probe.geometry).as_ref()?.static_clearance,
        ) {
            (Ok(()), Some(StaticClearance::Clear)) => Some(true),
            (Err(NavigationError::LocalGeometryBlocked), Some(StaticClearance::Blocked)) => {
                Some(false)
            }
            _ => None,
        }
    }

    /// Record only confirmed static geometry from this exact prefix check.
    /// One recent entry is enough to bias the next work at an unchanged pose.
    pub fn remember_ground_obstruction(
        &self,
        context: GroundPreviewContext,
        origin: WorldPosition,
        failure: &GroundRoutePreviewFailure,
    ) -> Option<GroundObstructionWitness> {
        let segment = failure.segment.filter(|_| failure.static_obstruction)?;
        let witness = GroundObstructionWitness {
            context,
            origin,
            segment,
            recorded_at: Instant::now(),
        };
        *lock_recover(&self.recent_obstruction) = Some(witness);
        Some(witness)
    }

    /// Revalidate the recorded exact segment against the current loaded assets
    /// before it can affect ranking. This never authorizes a movement or
    /// permanently excludes a model/polygon; changed or missing assets yield.
    pub fn recent_ground_obstruction(
        &self,
        context: GroundPreviewContext,
        origin: WorldPosition,
    ) -> bool {
        let memo = *lock_recover(&self.recent_obstruction);
        memo.is_some_and(|memo| {
            memo.recorded_at.elapsed() <= Duration::from_secs(30)
                && self.revalidate_ground_obstruction(memo, context, origin)
        })
    }

    /// Revalidate the particular segment associated with a failed candidate,
    /// independent of its recording age or a later write to the latest-advisory
    /// memo. Only a new positive static check can affect a scoped retry.
    pub fn revalidate_ground_obstruction(
        &self,
        memo: GroundObstructionWitness,
        context: GroundPreviewContext,
        origin: WorldPosition,
    ) -> bool {
        if !memo.context.matches(context) || memo.origin != origin {
            return false;
        }
        self.static_segment_still_blocked(memo.segment, self.maximum_step)
    }

    fn static_segment_still_blocked(
        &self,
        segment: (WorldPosition, Vec3),
        maximum_step: f32,
    ) -> bool {
        let Some(nav) = self.navigation.as_ref() else {
            return false;
        };
        let probe = self.isolated_probe(maximum_step);
        let (from, to) = segment;
        probe
            .validate_local_geometry(
                nav,
                from,
                MovementStep {
                    next: to,
                    ground_heights: None,
                    remaining: 0.,
                    remaining_basis: RouteDistanceBasis::ThreeD,
                    remaining_target: to,
                },
            )
            .is_err()
            && probe.local_geometry_failure(from)
                == Some(LocalGeometryFailureKind::StaticObstruction)
    }

    /// Exact failure must be at a known loaded tile with no origin polygon.
    /// Absent assets and ordinary blocked/unsafe/stale paths cannot qualify.
    pub fn missing_origin_support(&self, current: WorldPosition) -> bool {
        let guard = lock_recover(&self.geometry);
        guard.as_ref().is_some_and(|e| {
            e.map == current.map
                && e.recorded_at.elapsed() <= LOCAL_VISION_MAX_AGE
                && e.assessment == Some(LocalRouteAssessment::Blocked)
                && e.probes.as_ref().and_then(|p| p.first()).copied()
                    == Some([current.point.x, current.point.y, current.point.z])
                && e.sample.as_ref().is_some_and(|s| {
                    s.points
                        .first()
                        .is_some_and(|p| p.available && p.height.is_none())
                        && s.points.iter().all(|p| p.available)
                })
        })
    }

    fn structural_departure_surface(
        &self,
        current: WorldPosition,
        landing: Vec3,
    ) -> Option<RouteSurface> {
        let nav = self.navigation.as_ref()?;
        if !current.point.is_finite()
            || !landing.is_finite()
            || current.point.distance(landing) > 0.7
        {
            return None;
        }
        let probes = local_segment_points(current.point, landing)?;
        let sample = nav.local_geometry_sample(current.map, &probes)?;
        if sample.assess(
            Instant::now(),
            LOCAL_VISION_MAX_AGE,
            LOCAL_VISION_MAX_DROP_YARDS,
        ) != LocalRouteAssessment::Blocked
            || sample.points.first()?.height.is_some()
            || !sample.points.iter().all(|p| p.available)
        {
            return None;
        }
        let first = sample.points.iter().position(|p| p.height.is_some())?;
        if sample.points[first..].iter().any(|p| p.height.is_none()) {
            return None;
        }
        let endpoint = sample.points.last()?;
        // Keep the short suffix on the same proven polygon. A new portal
        // transition requires the ordinary route planner, never a bridge over
        // an adjacent disconnected polygon or stacked floor.
        if sample.points[first..]
            .iter()
            .any(|p| p.tile != endpoint.tile || p.polygon != endpoint.polygon)
        {
            return None;
        }
        let observed = nav.cached_surface_candidates(
            current.map,
            &[SurfaceProbe {
                point: [landing.x, landing.y, landing.z],
                raw_terrain_height: None,
                route_height: None,
                previous: None,
            }],
        );
        let observation = observed.first()?;
        let height = crate::detour::observed_ground_height(observation)?;
        let identity = observation.selected?;
        if endpoint.tile != Some(identity.tile)
            || endpoint.polygon != Some(identity.polygon)
            || (height - landing.z).abs() > crate::vmap::FLOOR_MATCH_YARDS
        {
            return None;
        }
        let surface = nav
            .route_surfaces(current.map, &[[landing.x, landing.y, height]])
            .into_iter()
            .next()
            .flatten()?;
        if surface.identity != identity || surface.kind != crate::detour::SurfaceKind::Ground {
            return None;
        }
        let agent = nav.ground_agent(current.map, &probes)?;
        let started = Instant::now();
        let mut cache = lock_recover(&self.floors);
        if !cache.verifies_structural_departure(
            &self.vmaps_dir,
            current.map,
            current.point,
            landing,
            agent,
            started,
        ) || cache.clearance(&self.vmaps_dir, current.map, current.point, landing, agent)
            != StaticClearance::Clear
        {
            return None;
        }
        (sample.assess(
            Instant::now(),
            LOCAL_VISION_MAX_AGE,
            LOCAL_VISION_MAX_DROP_YARDS,
        ) == LocalRouteAssessment::Blocked)
            .then_some(surface)
    }

    /// Re-evaluate a typed proof at the actual pose; no ordinary MMAP step
    /// gate changes. A mismatch or insufficient current packet budget fails.
    pub fn validate_structural_departure(
        &self,
        current: WorldPosition,
        departure: StructuralSupportDeparture,
    ) -> Result<MovementStep, NavigationError> {
        if current.map != departure.origin.map
            || current.point.distance(departure.origin.point) > 0.001
            || current.point.distance(departure.landing) > self.maximum_step
        {
            return Err(NavigationError::LocalGeometryStale);
        }
        let surface = self
            .structural_departure_surface(current, departure.landing)
            .ok_or(NavigationError::LocalGeometryBlocked)?;
        if surface != departure.surface {
            return Err(NavigationError::LocalGeometryStale);
        }
        Ok(MovementStep {
            next: departure.landing,
            ground_heights: Some((surface.height, departure.landing.z)),
            remaining: current.point.distance(departure.landing),
            remaining_basis: RouteDistanceBasis::ThreeD,
            remaining_target: departure.landing,
        })
    }

    /// Confirm the actual observed landing against the same MMAP asset and
    /// physical WMO floor; this is not a claim about position provenance.
    pub fn confirms_structural_landing(
        &self,
        current: WorldPosition,
        departure: StructuralSupportDeparture,
    ) -> bool {
        if current.map != departure.origin.map
            || !current.point.is_finite()
            || current.point.distance(departure.landing) > 0.15
        {
            return false;
        }
        let Some(nav) = self.navigation.as_ref() else {
            return false;
        };
        let points = [[current.point.x, current.point.y, current.point.z]];
        let sample = nav.cached_surface_samples(current.map, &points);
        if !sample.first().is_some_and(|p| {
            p.available
                && p.tile == Some(departure.surface.identity.tile)
                && p.polygon == Some(departure.surface.identity.polygon)
                && p.height.is_some()
        }) {
            return false;
        }
        let surface = nav
            .route_surfaces(current.map, &points)
            .into_iter()
            .next()
            .flatten();
        if surface.is_none_or(|s| {
            s.identity != departure.surface.identity
                || s.asset_identity != departure.surface.asset_identity
        }) {
            return false;
        }
        let Some(agent) = nav.ground_agent(current.map, &points) else {
            return false;
        };
        lock_recover(&self.floors)
            .verified_support_height(&self.vmaps_dir, current.map, current.point, agent)
            .is_some_and(|h| crate::vmap::FloorCache::contact_matches_pose(h, current.point))
    }

    pub fn plan_structural_departure(
        &self,
        current: WorldPosition,
        goal: Vec3,
        cancelled: &(dyn Fn() -> bool + Sync),
        allowed: impl Fn(&PlannedRoute, Vec3) -> bool,
    ) -> Result<Option<(StructuralSupportDeparture, PlannedRoute)>, NavigationError> {
        let nav = self
            .navigation
            .as_ref()
            .ok_or(NavigationError::MissingNavigationData)?;
        let started = Instant::now();
        let stopped = || cancelled() || started.elapsed() >= Duration::from_millis(350);
        let heading = (goal.y - current.point.y).atan2(goal.x - current.point.x);
        let origin = [[current.point.x, current.point.y, current.point.z]];
        let Some(agent) = nav.ground_agent(current.map, &origin) else {
            return Ok(None);
        };
        let origin_samples = nav.cached_surface_samples(current.map, &origin);
        if !origin_samples
            .first()
            .is_some_and(|p| p.available && p.height.is_none())
        {
            return Ok(None);
        }
        for distance in [0.6, 0.45] {
            for offset in [0., -1., 1., -2., 2., -4., 4., 8.] {
                if cancelled() {
                    return Err(NavigationError::RoutePlanningCancelled);
                }
                if stopped() {
                    return Ok(None);
                }
                let angle = heading + offset * std::f32::consts::FRAC_PI_8;
                let point = Vec3::new(
                    current.point.x + distance * angle.cos(),
                    current.point.y + distance * angle.sin(),
                    current.point.z,
                );
                let support = lock_recover(&self.floors).verified_support_height(
                    &self.vmaps_dir,
                    current.map,
                    point,
                    agent,
                );
                let Some(z) = support else {
                    continue;
                };
                let landing = Vec3 { z, ..point };
                let Some(surface) = self.structural_departure_surface(current, landing) else {
                    continue;
                };
                let Ok(plan) = self.plan_route_cancellable(
                    WorldPosition {
                        point: landing,
                        ..current
                    },
                    goal,
                    &stopped,
                ) else {
                    continue;
                };
                if plan.integrity_issue().is_some()
                    || plan.surfaces.first().copied().flatten().is_none_or(|s| {
                        s.identity != surface.identity || s.asset_identity != surface.asset_identity
                    })
                    || !allowed(&plan, landing)
                {
                    continue;
                }
                if cancelled() {
                    return Err(NavigationError::RoutePlanningCancelled);
                }
                if stopped() {
                    return Ok(None);
                }
                return Ok(Some((
                    StructuralSupportDeparture {
                        origin: current,
                        landing,
                        surface,
                    },
                    plan,
                )));
            }
        }
        Ok(None)
    }

    pub fn clear_route(&self) {
        *lock_recover(&self.route) = None;
        *lock_recover(&self.geometry) = None;
    }

    /// Invalidate only a corridor that would otherwise be reused by this
    /// failed movement's current pose and destination. An unrelated installed
    /// route must survive cleanup of old work.
    pub fn invalidate_matching_route(&self, current: WorldPosition, destination: Vec3) -> bool {
        let mut route = lock_recover(&self.route);
        if !route
            .as_ref()
            .is_some_and(|cursor| cursor.matches(current, destination))
        {
            return false;
        }
        *route = None;
        drop(route);
        *lock_recover(&self.geometry) = None;
        true
    }

    // A summon can move the player within the same map. Never follow the
    // old corridor from the new position, even when the goal is unchanged.
    pub fn route_is_ready(&self, current: WorldPosition, destination: Vec3) -> bool {
        lock_recover(&self.route)
            .as_ref()
            .is_some_and(|route| route.matches(current, destination))
    }

    pub fn has_navigation_data(&self) -> bool {
        self.navigation.is_some()
    }

    /// Cheap travel heading and route revision from the same matching
    /// installed cursor. Inspect the next waypoint instead of staring through
    /// walls toward the final goal. Does not advance or create a route.
    pub fn local_vision_context(
        &self,
        current: WorldPosition,
        destination: Vec3,
    ) -> Option<(f32, Option<u64>)> {
        if !current.point.is_finite() || !destination.is_finite() {
            return None;
        }
        let guard = lock_recover(&self.route);
        let (target, revision) = match guard
            .as_ref()
            .filter(|route| route.matches(current, destination))
        {
            Some(route) => {
                let target = route
                    .points
                    .iter()
                    .skip(route.index)
                    .find(|point| current.point.distance(**point) > INTERMEDIATE_WAYPOINT_RANGE)
                    .copied()
                    .unwrap_or(route.destination);
                (target, Some(route.revision))
            }
            None => (destination, None),
        };
        let dx = target.x - current.point.x;
        let dy = target.y - current.point.y;
        (dx.hypot(dy).is_finite() && dx.hypot(dy) > 0.05).then_some((dy.atan2(dx), revision))
    }

    /// Capture only an explicitly matched route's bounded floor reference.
    /// A request without a matching route has no route anchor at all; a
    /// superseded revision must not accidentally inherit the new route's Z.
    fn local_vision_route_positions(
        &self,
        current: WorldPosition,
        route_revision: Option<u64>,
    ) -> Option<Vec<[f32; 3]>> {
        let origin = [current.point.x, current.point.y, current.point.z];
        let Some(revision) = route_revision else {
            return Some(vec![origin]);
        };
        let guard = lock_recover(&self.route);
        let route = guard.as_ref().filter(|route| {
            route.revision == revision
                && route.map == current.map
                && route.last_position.distance(current.point) <= ROUTE_LOOKAHEAD_DISTANCE
        })?;
        Some(
            std::iter::once(origin)
                .chain(
                    route
                        .points
                        .iter()
                        .skip(route.index)
                        .take(128)
                        .map(|point| [point.x, point.y, point.z]),
                )
                .collect(),
        )
    }

    /// Unanchored local fan for callers without a matching route context.
    pub fn sample_local_vision(
        &self,
        current: WorldPosition,
        facing: f32,
    ) -> Option<LocalVisionFrame> {
        self.sample_local_vision_for_route(current, facing, None)
    }

    /// Sample a bounded advisory fan ahead of travel. The route revision must
    /// come from `local_vision_context`; if a specified revision was replaced,
    /// no frame is returned. Local tile loading belongs off the movement clock.
    /// No route is installed or mutated; the existing step validator remains
    /// the authority even when the advisory frame is clear.
    pub fn sample_local_vision_for_route(
        &self,
        current: WorldPosition,
        facing: f32,
        route_revision: Option<u64>,
    ) -> Option<LocalVisionFrame> {
        let sampled_at = Instant::now();
        let navigation = self.navigation.as_ref()?;
        let points = local_vision_points(current, facing)?;
        // Release the cursor lock before loading any geometry.
        let route_positions = self.local_vision_route_positions(current, route_revision)?;
        let probes: Vec<_> = points
            .iter()
            .map(|point| SurfaceProbe {
                point: *point,
                // Raw terrain cannot establish the floor of a bridge,
                // basement, or multilevel interior. The navmesh sensor is
                // advisory, and an unsupported origin yields unknown.
                raw_terrain_height: None,
                route_height: nearby_route_height(*point, &route_positions),
                previous: None,
            })
            .collect();
        let surfaces = navigation.cached_surface_candidates(current.map, &probes);
        // A physical contact may differ from the mesh reference. Require existing
        // independent WMO support at the actual pose before bridging that offset.
        let mut cache = self.floors.try_lock().ok();
        let verified_contact = surfaces.first().and_then(|surface| {
            let height = surface.selected_candidate()?.height;
            if (height - current.point.z).abs() <= crate::detour::VISION_ORIGIN_GROUND_TOLERANCE {
                return None;
            }
            let agent = navigation.ground_agent(
                current.map,
                &[[current.point.x, current.point.y, current.point.z]],
            )?;
            cache.as_mut()?.verified_support_height(
                &self.vmaps_dir,
                current.map,
                current.point,
                agent,
            )
        });
        let mut frame = LocalVisionFrame::from_observations(
            current,
            facing,
            sampled_at,
            &surfaces,
            LOCAL_VISION_MAX_DROP_YARDS,
            verified_contact,
        )?;
        // Use the same swept-body query as execution for nearby advisory
        // cells. Keep ground support and static clearance distinct. Never
        // wait for the movement clock's cache; stop admitting cells when
        // the advisory time budget expires.
        if let Some(mut cache) = cache {
            use crate::detour::{VISION_COLUMNS, VisionCell, VisionOriginSupport};
            let contact_reference = frame.origin_support == VisionOriginSupport::VerifiedContact;
            let mut last_contact = [current.point; VISION_COLUMNS];
            let budget = Instant::now();
            let mut columns: Vec<_> = (0..VISION_COLUMNS).collect();
            columns.sort_by_key(|col| (col * 2 + 1).abs_diff(VISION_COLUMNS));
            'rows: for row in 0..crate::detour::VISION_COLLISION_ROWS {
                for &column in &columns {
                    if budget.elapsed() >= Duration::from_millis(25) {
                        break 'rows;
                    }
                    if frame.cells[row][column] != VisionCell::Clear
                        || (row > 0
                            && !matches!(
                                frame.static_clearance[row - 1][column],
                                StaticClearance::Clear | StaticClearance::Separating
                            ))
                    {
                        continue;
                    }
                    let Some(height) = frame.ground_heights[row][column] else {
                        continue;
                    };
                    let p = points[1 + row * VISION_COLUMNS + column];
                    let mut to = Vec3::new(p[0], p[1], height);
                    let mut from = if row == 0 {
                        current.point
                    } else {
                        let p = points[1 + (row - 1) * VISION_COLUMNS + column];
                        let Some(height) = frame.ground_heights[row - 1][column] else {
                            continue;
                        };
                        Vec3::new(p[0], p[1], height)
                    };
                    let Some(agent) = navigation
                        .ground_agent(current.map, &[[from.x, from.y, from.z], [to.x, to.y, to.z]])
                    else {
                        continue;
                    };
                    if contact_reference {
                        from = last_contact[column];
                        let Some(contact) =
                            cache.verified_support_height(&self.vmaps_dir, current.map, to, agent)
                        else {
                            continue;
                        };
                        to.z = contact;
                    }
                    if !agent.supports_grade(from, to) {
                        frame.cells[row][column] = VisionCell::UnsafeDrop;
                        if to.z < from.z
                            && (VISION_COLUMNS / 2 - 1..=VISION_COLUMNS / 2).contains(&column)
                        {
                            frame.drop_ahead = true;
                        }
                        continue;
                    }
                    frame.static_clearance[row][column] =
                        cache.clearance(&self.vmaps_dir, current.map, from, to, agent);
                    last_contact[column] = to;
                }
            }
        }
        frame.refresh_support_clearance();
        Some(frame)
    }

    /// Accept an authored waypoint only when MMAP projects it onto a nearby
    /// ground polygon without materially changing its position.
    pub fn validate_grounded_waypoint(
        &self,
        position: WorldPosition,
    ) -> Result<(), NavigationError> {
        let navigation = self
            .navigation
            .as_ref()
            .ok_or(NavigationError::MissingNavigationData)?;
        if !position.point.is_finite() || !position.orientation.is_finite() {
            return Err(NavigationError::InvalidCoordinate);
        }
        let projected = navigation.project_walkable_position(
            position.map,
            (position.point.x, position.point.y, position.point.z),
            false,
            &|| false,
        )?;
        let horizontal = (projected[0] - position.point.x).hypot(projected[1] - position.point.y);
        let vertical = (projected[2] - position.point.z).abs();
        if horizontal > 1.0 || vertical > 1.0 {
            return Err(NavigationError::ProjectionTooFar);
        }
        let sample = [[projected[0], projected[1], projected[2]]];
        let surface = navigation
            .route_surfaces(position.map, &sample)
            .into_iter()
            .next()
            .flatten()
            .ok_or(NavigationError::MissingRouteSurface)?;
        if surface.kind != crate::detour::SurfaceKind::Ground {
            return Err(NavigationError::NonGroundSurface);
        }
        Ok(())
    }

    /// Project a map-aware goal's horizontal coordinates onto ground. Require
    /// a close horizontal match; the source may not know the destination Z.
    pub fn project_grounded_waypoint(
        &self,
        position: WorldPosition,
    ) -> Result<WorldPosition, NavigationError> {
        self.project_grounded_waypoint_until(position, &|| false)
    }

    fn project_grounded_waypoint_until(
        &self,
        position: WorldPosition,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<WorldPosition, NavigationError> {
        let navigation = self
            .navigation
            .as_ref()
            .ok_or(NavigationError::MissingNavigationData)?;
        if !position.point.is_finite() || !position.orientation.is_finite() {
            return Err(NavigationError::InvalidCoordinate);
        }
        let projected = navigation.project_walkable_position(
            position.map,
            (position.point.x, position.point.y, position.point.z),
            false,
            cancelled,
        )?;
        if (projected[0] - position.point.x).hypot(projected[1] - position.point.y) > 1.0 {
            return Err(NavigationError::ProjectionTooFar);
        }
        let sample = [[projected[0], projected[1], projected[2]]];
        let surface = navigation
            .route_surfaces_cancellable(position.map, &sample, cancelled)?
            .into_iter()
            .next()
            .flatten()
            .ok_or(NavigationError::MissingRouteSurface)?;
        if surface.kind != crate::detour::SurfaceKind::Ground {
            return Err(NavigationError::NonGroundSurface);
        }
        Ok(WorldPosition {
            map: position.map,
            point: Vec3::new(projected[0], projected[1], projected[2]),
            orientation: position.orientation,
        })
    }

    /// A map marker supplies XY only. Seed from terrain rather than
    /// treating missing Z as sea level, then require ordinary MMAP grounding.
    /// This is a search hint, not evidence of an indoor floor or an action target.
    pub fn project_grounded_map_marker(
        &self,
        mut position: WorldPosition,
    ) -> Result<WorldPosition, NavigationError> {
        position.point.z =
            self.terrain
                .ground_height(position.map, position.point.x, position.point.y)?;
        self.project_grounded_waypoint(position)
    }

    /// Classify the server-observed position against a nearby Detour floor.
    /// Missing or distant mesh data stays unknown.
    /// Same geometry caches as movement and vision, evaluated off the lane.
    pub fn local_environment(
        &self,
        position: WorldPosition,
        tables: &crate::environment::EnvironmentTables,
    ) -> crate::environment::LocalEnvironmentEvidence {
        let at = Instant::now();
        let terrain = self.terrain.area_ground(position);
        let wmo =
            self.floors.try_lock().ok().and_then(|mut cache| {
                cache.area_floor(&self.vmaps_dir, position.map, position.point)
            });
        crate::environment::LocalEnvironmentEvidence::assess(tables, position, at, terrain, wmo)
    }

    pub fn static_asset_roots(&self) -> Option<[&Path; 3]> {
        Some([
            self.terrain.maps_dir(),
            self.navigation.as_ref()?.mmaps_dir(),
            &self.vmaps_dir,
        ])
    }

    pub fn ground_surface_identity(
        &self,
        position: WorldPosition,
    ) -> Option<crate::detour::SurfaceIdentity> {
        let navigation = self.navigation.as_ref()?;
        navigation
            .route_surfaces(
                position.map,
                &[[position.point.x, position.point.y, position.point.z]],
            )
            .into_iter()
            .next()
            .flatten()
            .filter(|surface| surface.kind == crate::detour::SurfaceKind::Ground)
            .map(|surface| surface.identity)
    }

    /// Positive clearance for the exact latest checked step, not a prefix or
    /// a transport acknowledgement. Separating escape is intentionally not a
    /// proof of a discretionary ingress step.
    pub fn positively_checked_ground_step(&self, current: WorldPosition, next: Vec3) -> bool {
        lock_recover(&self.geometry)
            .as_ref()
            .is_some_and(|evidence| {
                evidence.map == current.map
                    && evidence.recorded_at.elapsed() <= LOCAL_VISION_MAX_AGE
                    && evidence.assessment == Some(LocalRouteAssessment::Clear)
                    && evidence.static_clearance == Some(StaticClearance::Clear)
                    && evidence.probes.as_ref().is_some_and(|probes| {
                        probes.first() == Some(&[current.point.x, current.point.y, current.point.z])
                            && probes.last() == Some(&[next.x, next.y, next.z])
                    })
            })
    }

    pub fn surface_kind_at(&self, position: WorldPosition) -> Option<crate::detour::SurfaceKind> {
        let navigation = self.navigation.as_ref()?;
        let point = [[position.point.x, position.point.y, position.point.z]];
        navigation
            .route_surfaces(position.map, &point)
            .into_iter()
            .next()
            .flatten()
            .map(|surface| surface.kind)
    }

    pub fn plan_route_cancellable(
        &self,
        current: WorldPosition,
        destination: Vec3,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<PlannedRoute, NavigationError> {
        self.plan_route_cancellable_with_straightness(current, destination, 1.0, cancelled)
    }

    pub fn plan_route_cancellable_with_straightness(
        &self,
        current: WorldPosition,
        destination: Vec3,
        path_straightness: f32,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<PlannedRoute, NavigationError> {
        within_route_planning_budget(cancelled, Instant::now(), |route_cancelled| {
            let navigation = self
                .navigation
                .as_ref()
                .ok_or(NavigationError::MissingNavigationData)?;
            let straightness = if path_straightness.is_finite() {
                path_straightness.clamp(0.0, 1.0)
            } else {
                1.0
            };
            if let Some(waypoints) =
                routine_route_waypoints(current.point, destination, straightness)
            {
                // Choose a stable side for this route. If that side is not reachable,
                // try the other side, then fall back to the direct route below.
                let side = ((current.point.x.to_bits() ^ destination.y.to_bits()) & 1) as usize;
                for waypoint in [waypoints[side], waypoints[1 - side]] {
                    if let Ok(plan) =
                        self.plan_route_via_until(current, waypoint, destination, route_cancelled)
                        && plan.integrity_issue().is_none()
                    {
                        return Ok(plan);
                    }
                }
            }
            let route_points = navigation.route_cancellable(
                current.map,
                (current.point.x, current.point.y, current.point.z),
                (destination.x, destination.y, destination.z),
                false,
                route_cancelled,
            )?;
            let surfaces = navigation.route_surfaces_cancellable(
                current.map,
                &route_points,
                route_cancelled,
            )?;
            let points: Vec<Vec3> = route_points
                .into_iter()
                .map(|point| Vec3::new(point[0], point[1], point[2]))
                .collect();
            planned_route(current.map, destination, points, surfaces)
        })
    }

    /// Plan exactly one ordinary candidate; the caller's shared cancellation
    /// fence covers all candidates. Raw planners remain available for replay
    /// and specialized recovery without recursively invoking selection.
    pub fn plan_ordinary_route_candidate(
        &self,
        current: WorldPosition,
        destination: Vec3,
        candidate: OrdinaryRouteCandidate,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<PlannedRoute, NavigationError> {
        match candidate {
            OrdinaryRouteCandidate::Direct => {
                self.plan_route_cancellable(current, destination, cancelled)
            }
            OrdinaryRouteCandidate::RoutineVia { waypoint, .. } => {
                within_route_planning_budget(cancelled, Instant::now(), |route_cancelled| {
                    self.plan_route_via_until(current, waypoint, destination, route_cancelled)
                })
            }
        }
    }

    /// Plan both legs through a caller-selected waypoint. The joined route
    /// keeps the original destination and carries ground surfaces throughout.
    pub fn plan_ground_route_via(
        &self,
        current: WorldPosition,
        waypoint: Vec3,
        destination: Vec3,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<PlannedRoute, NavigationError> {
        within_route_planning_budget(cancelled, Instant::now(), |route_cancelled| {
            let waypoint = self.project_grounded_waypoint_until(
                WorldPosition {
                    point: waypoint,
                    ..current
                },
                route_cancelled,
            )?;
            self.plan_route_via_until(current, waypoint.point, destination, route_cancelled)
        })
    }

    fn plan_route_via_until(
        &self,
        current: WorldPosition,
        waypoint: Vec3,
        destination: Vec3,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<PlannedRoute, NavigationError> {
        let nav = self
            .navigation
            .as_ref()
            .ok_or(NavigationError::MissingNavigationData)?;
        let as_xyz = |v: Vec3| (v.x, v.y, v.z);
        let mut points = nav.route_cancellable(
            current.map,
            as_xyz(current.point),
            as_xyz(waypoint),
            false,
            cancelled,
        )?;
        let &[x, y, z] = points.last().ok_or(NavigationError::EmptyRoute)?;
        let second = nav.route_cancellable(
            current.map,
            (x, y, z),
            as_xyz(destination),
            false,
            cancelled,
        )?;
        let second_start = *second.first().ok_or(NavigationError::EmptyRoute)?;
        if route_length(&[[x, y, z], second_start]) > 0.25 {
            return Err(NavigationError::RouteCursorMissing);
        }
        points.extend(second.into_iter().skip(1));
        let length = route_length(&points);
        let distance = (destination.x - current.point.x).hypot(destination.y - current.point.y);
        if !length.is_finite() || length > distance * 2.0 + 40.0 {
            return Err(NavigationError::RetryExhausted);
        }
        let surfaces = nav.route_surfaces_cancellable(current.map, &points, cancelled)?;
        let points = points
            .into_iter()
            .map(|[x, y, z]| Vec3::new(x, y, z))
            .collect();
        planned_route(current.map, destination, points, surfaces)
    }

    /// Limit route planning to one active job per shared controller.
    pub fn plan_route_bounded_cancellable(
        &self,
        current: WorldPosition,
        destination: Vec3,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<PlannedRoute, NavigationError> {
        let _permit = self.try_acquire_route_planning_slot()?;
        self.plan_route_cancellable(current, destination, cancelled)
    }

    pub fn try_acquire_route_planning_slot(
        &self,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, NavigationError> {
        self.route_planning_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| NavigationError::RoutePlannerBusy)
    }

    pub fn install_route(&self, plan: PlannedRoute, current: Vec3) {
        *lock_recover(&self.geometry) = None;
        let index = usize::from(plan.points.len() > 1);
        *lock_recover(&self.route) = Some(RouteCursor {
            revision: self
                .route_revision
                .fetch_add(1, Ordering::Relaxed)
                .wrapping_add(1),
            last_position: current,
            map: plan.map,
            destination: plan.destination,
            measurements: PlannedRouteMeasurements::measure(
                current,
                plan.destination,
                &plan.points,
            ),
            remaining_distances: RouteCursor::remaining_distances(&plan.points),
            points: plan.points,
            surfaces: plan.surfaces,
            index,
        });
        self.advance_route_cursor(current);
    }

    pub fn next_step(
        &self,
        current: WorldPosition,
        destination: Vec3,
        acceptable_range: f32,
        mode: LocomotionMode,
    ) -> Result<Option<MovementStep>, NavigationError> {
        self.next_step_with_3d_arrival(current, destination, acceptable_range, mode, false)
    }

    pub fn next_step_with_3d_arrival(
        &self,
        current: WorldPosition,
        destination: Vec3,
        acceptable_range: f32,
        mode: LocomotionMode,
        use_3d_arrival: bool,
    ) -> Result<Option<MovementStep>, NavigationError> {
        *lock_recover(&self.geometry) = None;
        if mode == LocomotionMode::Flight {
            self.clear_route();
            return next_step_with_3d_arrival(
                current.point,
                destination,
                self.maximum_step,
                acceptable_range,
                mode,
                use_3d_arrival,
            );
        }
        let Some(navigation) = self.navigation.as_ref() else {
            let Some(mut step) = next_step_with_3d_arrival(
                current.point,
                destination,
                self.maximum_step,
                acceptable_range,
                LocomotionMode::Ground,
                use_3d_arrival,
            )?
            else {
                return Ok(None);
            };
            step.next =
                budgeted_ground_contact(current.point, step.next, self.maximum_step, |probe| {
                    self.terrain.ground_height(current.map, probe.x, probe.y)
                })?;
            return Ok(Some(step));
        };
        // The route cursor already advances past reached intermediate points.
        let (waypoint, route_index, final_waypoint) =
            self.ground_route_waypoint(navigation, current, destination)?;
        let target = RouteStepTarget {
            waypoint,
            index: route_index,
            final_waypoint,
        };
        let result = self.checked_routed_ground_step(
            navigation,
            current,
            target,
            acceptable_range,
            use_3d_arrival,
        );
        if !matches!(result, Err(NavigationError::LocalGeometryBlocked))
            || self.local_geometry_failure(current)
                != Some(LocalGeometryFailureKind::StaticObstruction)
        {
            return result;
        }

        // A full step can touch a shallow stair riser before its feet reach
        // the next tread. Retry only shorter collinear steps toward the same
        // already accepted waypoint. Each candidate repeats the normal
        // grounding, grade, exact support and static body checks. Never
        // approach a known obstacle through it or introduce lateral steering.
        let original = lock_recover(&self.geometry).clone();
        let started = Instant::now();
        let old_distance = (waypoint.x - current.point.x).hypot(waypoint.y - current.point.y);
        // Keep the usual first retry. A slightly longer stride can land
        // on a verified incline when a shorter one stops below its lip.
        for fraction in [0.6, 0.7, 0.4, 0.25] {
            let maximum = self.maximum_step * fraction;
            if maximum < 0.10 || started.elapsed() >= Duration::from_millis(35) {
                break;
            }
            let controller = self.clone().with_maximum_step(maximum);
            let Ok(Some(step)) = controller.checked_routed_ground_step(
                navigation,
                current,
                target,
                acceptable_range,
                use_3d_arrival,
            ) else {
                continue;
            };
            let progress =
                old_distance - (waypoint.x - step.next.x).hypot(waypoint.y - step.next.y);
            // No microsteps that perpetuate a collision loop.
            if progress < 0.10 {
                continue;
            }
            if let Some(evidence) = lock_recover(&self.geometry).as_mut() {
                evidence.shortened_for_static_obstruction = true;
            }
            return Ok(Some(step));
        }
        *lock_recover(&self.geometry) = original;
        result
    }

    fn checked_routed_ground_step(
        &self,
        navigation: &NavigationData,
        current: WorldPosition,
        target: RouteStepTarget,
        acceptable_range: f32,
        use_3d_arrival: bool,
    ) -> Result<Option<MovementStep>, NavigationError> {
        let Some(mut step) = self.routed_ground_step(
            current,
            target.waypoint,
            target.final_waypoint,
            acceptable_range,
            use_3d_arrival,
        )?
        else {
            return Ok(None);
        };
        self.apply_routed_ground_height(
            navigation,
            current,
            target.waypoint,
            target.index,
            &mut step,
        )?;
        self.validate_local_geometry(navigation, current, step)?;
        Ok(Some(step))
    }

    fn validate_local_geometry(
        &self,
        navigation: &NavigationData,
        current: WorldPosition,
        step: MovementStep,
    ) -> Result<(), NavigationError> {
        let probes = local_segment_points(current.point, step.next);
        let sample = probes
            .as_ref()
            .and_then(|probes| navigation.local_geometry_sample(current.map, probes));
        let mut assessment = sample.as_ref().map(|s| {
            s.assess(
                Instant::now(),
                LOCAL_VISION_MAX_AGE,
                LOCAL_VISION_MAX_DROP_YARDS,
            )
        });
        let mut static_clearance = None;
        let mut static_blocker = None;
        if assessment == Some(LocalRouteAssessment::Clear) {
            static_clearance = Some(StaticClearance::Unknown);
            if let (Some(probes), Some(sample)) = (probes.as_ref(), sample.as_ref())
                && let Some(agent) = navigation.ground_agent(current.map, probes)
            {
                // Floor continuity is not enough: reject a steep climb even
                // when adjacent sampled heights are within the old delta cap.
                let grade_ok = agent.supports_grade(current.point, step.next)
                    && probes
                        .windows(2)
                        .zip(sample.points.windows(2))
                        .all(|(points, heights)| {
                            let (Some(from), Some(to)) = (heights[0].height, heights[1].height)
                            else {
                                return false;
                            };
                            agent.supports_grade(
                                Vec3::new(points[0][0], points[0][1], from),
                                Vec3::new(points[1][0], points[1][1], to),
                            )
                        });
                if grade_ok {
                    let (clearance, blocker) = lock_recover(&self.floors).clearance_evidence(
                        &self.vmaps_dir,
                        current.map,
                        current.point,
                        step.next,
                        agent,
                    );
                    static_clearance = Some(clearance);
                    static_blocker = blocker;
                    if sample.assess(
                        Instant::now(),
                        LOCAL_VISION_MAX_AGE,
                        LOCAL_VISION_MAX_DROP_YARDS,
                    ) == LocalRouteAssessment::Stale
                    {
                        assessment = Some(LocalRouteAssessment::Stale);
                    }
                } else {
                    assessment = Some(LocalRouteAssessment::UnsafeDrop);
                }
            }
        }
        *lock_recover(&self.geometry) = Some(GeometryEvidence {
            recorded_at: Instant::now(),
            map: current.map,
            probes,
            sample,
            assessment,
            static_clearance,
            static_blocker,
            shortened_for_static_obstruction: false,
            ground_contact_failure: None,
        });
        Self::validate_assessment(assessment.ok_or(NavigationError::LocalGeometryUnavailable)?)?;
        match static_clearance.unwrap_or(StaticClearance::Unknown) {
            StaticClearance::Clear | StaticClearance::Separating => Ok(()),
            StaticClearance::Blocked => Err(NavigationError::LocalGeometryBlocked),
            StaticClearance::Unknown => Err(NavigationError::LocalGeometryUnknown),
        }
    }

    fn validate_assessment(
        assessment: crate::detour::LocalRouteAssessment,
    ) -> Result<(), NavigationError> {
        use crate::detour::LocalRouteAssessment::*;
        match assessment {
            Clear => Ok(()),
            UnsafeDrop => Err(NavigationError::FloorDiscontinuity),
            Blocked => Err(NavigationError::LocalGeometryBlocked),
            Unknown => Err(NavigationError::LocalGeometryUnknown),
            Stale => Err(NavigationError::LocalGeometryStale),
        }
    }

    fn routed_ground_step(
        &self,
        current: WorldPosition,
        waypoint: Vec3,
        final_waypoint: bool,
        acceptable_range: f32,
        use_3d_arrival: bool,
    ) -> Result<Option<MovementStep>, NavigationError> {
        // Cursor tolerance is for advancing the route, not for braking.
        // Aim at each intermediate point without overshooting it.
        let step_range = if final_waypoint {
            acceptable_range
        } else {
            0.0
        };
        next_step_with_3d_arrival(
            current.point,
            waypoint,
            self.maximum_step,
            step_range,
            LocomotionMode::Ground,
            use_3d_arrival || !final_waypoint,
        )
    }

    /// Select the surface closest to the accepted route at tile seams.
    /// Refine small rasterization offsets only on matching outdoor ground.
    fn apply_routed_ground_height(
        &self,
        navigation: &NavigationData,
        current: WorldPosition,
        waypoint: Vec3,
        route_index: usize,
        step: &mut MovementStep,
    ) -> Result<(), NavigationError> {
        let surfaces = {
            let guard = lock_recover(&self.route);
            let route = guard.as_ref().ok_or(NavigationError::RouteCursorMissing)?;
            let current = route.surfaces.get(route_index).copied().flatten();
            let previous = route_index
                .checked_sub(1)
                .and_then(|i| route.surfaces.get(i))
                .copied()
                .flatten();
            [previous, current]
        };

        let mut last = None;
        // Use the same bounded grounding loop as terrain-only movement.
        // Every shortened horizontal position gets its own route and contact
        // height; never interpolate a Z sampled at a different position.
        let result =
            budgeted_ground_contact(current.point, step.next, self.maximum_step, |point| {
                let expected_z = route_segment_height(current.point, waypoint, point);
                let probe = [point.x, point.y, expected_z];
                let best = surfaces
                    .into_iter()
                    .flatten()
                    .filter_map(|surface| navigation.height_on_route_surface(surface, probe))
                    .min_by(|a, b| (a - expected_z).abs().total_cmp(&(b - expected_z).abs()));
                let route_z = if (point.x - waypoint.x).hypot(point.y - waypoint.y) < 0.01 {
                    waypoint.z
                } else {
                    best.unwrap_or(expected_z)
                };
                let probe = Vec3::new(point.x, point.y, route_z);
                let contact = self.contact_height(current, probe, Some(navigation));
                last = Some((probe, contact));
                Ok(contact)
            });
        if let Some((probe, height)) = last {
            if matches!(&result, Err(NavigationError::FloorDiscontinuity)) {
                self.record_ground_contact_discontinuity(current, probe, height);
            }
            step.ground_heights = Some((probe.z, height));
        }
        step.next = result?;
        Ok(())
    }

    fn record_ground_contact_discontinuity(
        &self,
        current: WorldPosition,
        requested: Vec3,
        sampled_floor_z: f32,
    ) {
        *lock_recover(&self.geometry) = Some(GeometryEvidence {
            recorded_at: Instant::now(),
            map: current.map,
            probes: None,
            sample: None,
            assessment: None,
            static_clearance: None,
            static_blocker: None,
            shortened_for_static_obstruction: false,
            ground_contact_failure: Some(GroundContactFailure {
                observed_z: current.point.z,
                destination: requested,
                sampled_floor_z,
                vertical_delta_yards: sampled_floor_z - current.point.z,
                maximum_vertical_delta_yards: MAX_GROUND_VERTICAL_STEP,
            }),
        });
    }

    fn contact_height(
        &self,
        current: WorldPosition,
        probe: Vec3,
        navigation: Option<&NavigationData>,
    ) -> f32 {
        let agent = navigation.and_then(|nav| {
            nav.ground_agent(
                current.map,
                &[
                    [current.point.x, current.point.y, current.point.z],
                    [probe.x, probe.y, probe.z],
                ],
            )
        });
        let floor = {
            let mut cache = lock_recover(&self.floors);
            match (navigation, agent) {
                (_, Some(agent)) => {
                    cache.support_height(&self.vmaps_dir, current.map, probe, agent)
                }
                (None, None) => cache.height(&self.vmaps_dir, current.map, probe),
                (Some(_), None) => None,
            }
        };
        if let Some(floor) = floor {
            // When VMAP, terrain, and MMAP all exist near the player, pick the
            // surface closest to the player's current elevation within
            // FLOOR_MATCH_YARDS so underground VMAP facets cannot drop a player
            // through solid ground. Caves/tunnels (terrain far above) and
            // bridges (floor closer than terrain) preserve the VMAP floor.
            if let Ok(terrain) = self.terrain.ground_height(current.map, probe.x, probe.y)
                && (terrain - current.point.z).abs() <= crate::vmap::FLOOR_MATCH_YARDS
                && (terrain - probe.z).abs() <= crate::vmap::FLOOR_MATCH_YARDS
                && (terrain - current.point.z).abs() < (floor - current.point.z).abs()
                // Do not bury the feet in a rising walkable model when the
                // route agrees with its height. The sweep still checks every face.
                && !agent.is_some_and(|agent| {
                    floor > terrain
                        && floor > current.point.z
                        && (probe.z - floor).abs() < (probe.z - terrain).abs()
                        && agent.supports_grade(current.point, Vec3 { z: floor, ..probe })
                })
            {
                return terrain;
            }
            return floor;
        }
        let Ok(terrain) = self.terrain.ground_height(current.map, probe.x, probe.y) else {
            return probe.z;
        };
        // Stay on continuous terrain across polygon boundaries. A single
        // elevated raster sample must not move the player to a different floor.
        let refined = if (terrain - probe.z).abs() <= crate::vmap::FLOOR_MATCH_YARDS
            && (terrain - current.point.z).abs() <= self.maximum_step
            && self
                .terrain
                .ground_height(current.map, current.point.x, current.point.y)
                .is_ok_and(|z| (z - current.point.z).abs() < 0.1)
        {
            terrain
        } else {
            refine_ground_height(probe.z, terrain)
        };
        // A small raw terrain raster correction must not turn a validated
        // routed grade into a vertical snap. Keep the MMAP surface only in
        // the existing half-yard refinement band; larger contradictions
        // still fail the ordinary execution checks. VMAP floor heights never
        // take this terrain-only fallback.
        if (refined - probe.z).abs() <= 0.5
            && let Some(agent) = agent
            && agent.supports_grade(current.point, probe)
            && !agent.supports_grade(
                current.point,
                Vec3 {
                    z: refined,
                    ..probe
                },
            )
        {
            return probe.z;
        }
        refined
    }

    fn ground_route_waypoint(
        &self,
        navigation: &NavigationData,
        current: WorldPosition,
        destination: Vec3,
    ) -> Result<(Vec3, usize, bool), NavigationError> {
        let needs_route = !self.route_is_ready(current, destination);
        if needs_route {
            let points = navigation.route(
                current.map,
                (current.point.x, current.point.y, current.point.z),
                (destination.x, destination.y, destination.z),
                false,
            )?;
            let route_points: Vec<[f32; 3]> = points;
            let surfaces = navigation.route_surfaces(current.map, &route_points);
            let points: Vec<Vec3> = route_points
                .into_iter()
                .map(|point| Vec3::new(point[0], point[1], point[2]))
                .collect();
            if points.is_empty() {
                return Err(NavigationError::EmptyRoute);
            }
            let index = usize::from(points.len() > 1);
            *lock_recover(&self.route) = Some(RouteCursor {
                revision: self
                    .route_revision
                    .fetch_add(1, Ordering::Relaxed)
                    .wrapping_add(1),
                last_position: current.point,
                map: current.map,
                destination,
                measurements: PlannedRouteMeasurements::measure(
                    current.point,
                    destination,
                    &points,
                ),
                remaining_distances: RouteCursor::remaining_distances(&points),
                points,
                surfaces,
                index,
            });
        }
        self.advance_route_cursor(current.point);
        let guard = lock_recover(&self.route);
        let route = guard.as_ref().ok_or(NavigationError::RouteCursorMissing)?;
        Ok((
            route
                .points
                .get(route.index)
                .copied()
                .unwrap_or(route.destination),
            route.index,
            route.index + 1 >= route.points.len(),
        ))
    }

    fn advance_route_cursor(&self, current: Vec3) {
        let mut guard = lock_recover(&self.route);
        let Some(route) = guard.as_mut() else {
            return;
        };
        route.last_position = current;
        while route.index + 1 < route.points.len() {
            let point = route.points[route.index];
            // Compare against the same collision floor used to execute the step.
            let on_waypoint = current.distance(point) <= INTERMEDIATE_WAYPOINT_RANGE;
            let near =
                (current.x - point.x).hypot(current.y - point.y) <= INTERMEDIATE_WAYPOINT_RANGE;
            if on_waypoint
                || (near && {
                    let player = WorldPosition {
                        map: route.map,
                        point: current,
                        orientation: 0.,
                    };
                    let z = self.contact_height(player, point, self.navigation.as_deref());
                    current.distance(Vec3 { z, ..point }) <= INTERMEDIATE_WAYPOINT_RANGE
                })
            {
                route.index += 1;
                continue;
            }
            let next = route.points[route.index + 1];
            if should_skip_dense_collinear_waypoint(current, point, next) {
                route.index += 1;
                continue;
            }
            break;
        }
    }
}

fn within_route_planning_budget<T>(
    cancelled: &(dyn Fn() -> bool + Sync),
    started_at: Instant,
    plan: impl FnOnce(&(dyn Fn() -> bool + Sync)) -> Result<T, NavigationError>,
) -> Result<T, NavigationError> {
    let interruption = || {
        if cancelled() {
            Some(NavigationError::RoutePlanningCancelled)
        } else if started_at.elapsed() >= ROUTE_PLANNING_DEADLINE {
            Some(NavigationError::RoutePlanningDeadlineExceeded)
        } else {
            None
        }
    };
    if let Some(cause) = interruption() {
        return Err(cause);
    }
    let result = plan(&|| interruption().is_some());
    // Recheck after the last operation too: a completed search must not
    // return a stale plan if its last phase exhausted the budget.
    match interruption() {
        Some(cause) => Err(cause),
        None => result,
    }
}

fn refine_ground_height(mesh: f32, terrain: f32) -> f32 {
    if (mesh - terrain).abs() <= 0.5 {
        terrain
    } else {
        mesh
    }
}

/// Apply the same movement budget to a grounded 3D step using routed or terrain support.
/// If a terrain height consumes budget vertically, shorten XY and sample
/// that exact location again. Never interpolate an unsampled terrain height.
fn budgeted_ground_contact(
    from: Vec3,
    proposed: Vec3,
    maximum_step: f32,
    mut ground_height: impl FnMut(Vec3) -> Result<f32, NavigationError>,
) -> Result<Vec3, NavigationError> {
    let mut probe = Vec3 {
        z: from.z,
        ..proposed
    };
    for _ in 0..6 {
        if probe.x == from.x && probe.y == from.y {
            return Err(NavigationError::VerticalOnlyMovement);
        }
        let height = ground_height(probe)?;
        if !height.is_finite() {
            return Err(NavigationError::InvalidCoordinate);
        }
        if (height - from.z).abs() > MAX_GROUND_VERTICAL_STEP {
            return Err(NavigationError::FloorDiscontinuity);
        }
        let grounded = Vec3 { z: height, ..probe };
        let distance = from.distance(grounded);
        if distance <= maximum_step {
            return Ok(grounded);
        }
        // For the observed rise, what horizontal length could fit in the
        // remaining 3D budget? If this surface is too high at any horizontal
        // distance, look closer to the current ground rather than gliding
        // toward the higher surface through unsupported air.
        let rise = (height - from.z).abs();
        let horizontal = (probe.x - from.x).hypot(probe.y - from.y);
        let horizontal_budget = ((maximum_step - rise).max(0.) * (maximum_step + rise)).sqrt();
        let fraction = if horizontal_budget > 0. {
            (horizontal_budget / horizontal).min(1.) * 0.998
        } else {
            0.5
        };
        let shortened = Vec3::new(
            (probe.x - from.x).mul_add(fraction, from.x),
            (probe.y - from.y).mul_add(fraction, from.y),
            from.z,
        );
        probe = if shortened == probe {
            Vec3::new(
                (probe.x - from.x).mul_add(0.5, from.x),
                (probe.y - from.y).mul_add(0.5, from.y),
                from.z,
            )
        } else {
            shortened
        };
    }
    Err(NavigationError::FloorDiscontinuity)
}

fn route_segment_height(current: Vec3, waypoint: Vec3, step: Vec3) -> f32 {
    let total = (waypoint.x - current.x).hypot(waypoint.y - current.y);
    if !total.is_finite() || total <= 0.001 {
        return waypoint.z;
    }
    let travelled = (step.x - current.x).hypot(step.y - current.y);
    let fraction = (travelled / total).clamp(0.0, 1.0);
    current.z + (waypoint.z - current.z) * fraction
}

fn should_skip_dense_collinear_waypoint(current: Vec3, point: Vec3, next: Vec3) -> bool {
    if !current.is_finite()
        || !point.is_finite()
        || !next.is_finite()
        || current.distance(next) > ROUTE_LOOKAHEAD_DISTANCE
    {
        return false;
    }
    // Compare incoming and outgoing segments, not just bearings from the
    // player: a waypoint followed by a reversal can have identical bearings.
    let a = [
        point.x - current.x,
        point.y - current.y,
        point.z - current.z,
    ];
    let b = [next.x - point.x, next.y - point.y, next.z - point.z];
    let a_len = a[0].hypot(a[1]).hypot(a[2]);
    let b_len = b[0].hypot(b[1]).hypot(b[2]);
    if !a_len.is_finite() || !b_len.is_finite() {
        return false;
    }
    // Different floors can have the same XY; a degenerate horizontal leg
    // with a vertical change is not a normal lookahead shortcut.
    if a[0].hypot(a[1]) <= 0.001 || b[0].hypot(b[1]) <= 0.001 {
        return false;
    }
    let dot = ((a[0] * b[0] + a[1] * b[1] + a[2] * b[2]) / (a_len * b_len)).clamp(-1.0, 1.0);
    dot.acos() <= ROUTE_LOOKAHEAD_MAX_ANGLE
}

fn lock_recover<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

pub fn next_step(
    current: Vec3,
    destination: Vec3,
    maximum_step: f32,
    acceptable_range: f32,
    mode: LocomotionMode,
) -> Result<Option<MovementStep>, NavigationError> {
    next_step_with_3d_arrival(
        current,
        destination,
        maximum_step,
        acceptable_range,
        mode,
        false,
    )
}

pub fn next_step_with_3d_arrival(
    current: Vec3,
    destination: Vec3,
    maximum_step: f32,
    acceptable_range: f32,
    mode: LocomotionMode,
    use_3d_arrival: bool,
) -> Result<Option<MovementStep>, NavigationError> {
    if !current.is_finite()
        || !destination.is_finite()
        || !maximum_step.is_finite()
        || !acceptable_range.is_finite()
        || maximum_step <= 0.0
        || acceptable_range < 0.0
    {
        return Err(NavigationError::InvalidCoordinate);
    }
    // Subtract in f64 so opposite finite f32 coordinates cannot produce
    // infinite deltas, and keep the remaining distance representable.
    let dx = f64::from(destination.x) - f64::from(current.x);
    let dy = f64::from(destination.y) - f64::from(current.y);
    let dz = f64::from(destination.z) - f64::from(current.z);
    let horizontal = dx.hypot(dy);
    let ground = mode == LocomotionMode::Ground;
    let range = f64::from(acceptable_range);
    let distance = if !ground || use_3d_arrival {
        horizontal.hypot(dz)
    } else {
        horizontal
    };
    if distance > f64::from(f32::MAX) {
        return Err(NavigationError::InvalidCoordinate);
    }
    if distance <= range {
        return Ok(None);
    }
    let (distance_along_step, target_range) = if ground {
        if horizontal == 0.0 {
            return Err(NavigationError::VerticalOnlyMovement);
        }
        // A 3D interaction sphere intersects the current floor in a smaller
        // circle; if the vertical gap exceeds the sphere, approach its center.
        let planar_range = if use_3d_arrival {
            let vertical = dz.abs();
            ((range - vertical).max(0.0) * (range + vertical)).sqrt()
        } else {
            range
        };
        (horizontal, planar_range)
    } else {
        (distance, range)
    };
    // Nudge just inside the arrival band to avoid rounding stalls, but
    // never past the actual waypoint (even at sub-quarter-yard distances).
    let step = (distance_along_step - target_range)
        .max(0.25)
        .min(f64::from(maximum_step))
        .min(distance_along_step);
    let scale = step / distance_along_step;
    let next = Vec3::new(
        dx.mul_add(scale, f64::from(current.x)) as f32,
        dy.mul_add(scale, f64::from(current.y)) as f32,
        if ground {
            current.z
        } else {
            dz.mul_add(scale, f64::from(current.z)) as f32
        },
    );
    Ok(Some(MovementStep {
        ground_heights: None,
        next,
        remaining: distance as f32,
        remaining_basis: if !ground || use_3d_arrival {
            RouteDistanceBasis::ThreeD
        } else {
            RouteDistanceBasis::Planar
        },
        remaining_target: destination,
    }))
}

pub fn crosses_exact_ground_portal(path: &[WorldPosition], portal: [Vec3; 2]) -> bool {
    let cross = |a: Vec3, b: Vec3| a.x * b.y - a.y * b.x;
    let p = portal[0];
    let q = portal[1];
    let edge = Vec3::new(q.x - p.x, q.y - p.y, q.z - p.z);
    path.windows(2).any(|segment| {
        let a = segment[0].point;
        let b = segment[1].point;
        let motion = Vec3::new(b.x - a.x, b.y - a.y, b.z - a.z);
        let offset = Vec3::new(p.x - a.x, p.y - a.y, p.z - a.z);
        let determinant = cross(motion, edge);
        if determinant.abs() < 0.0001 {
            return false;
        }
        let t = cross(offset, edge) / determinant;
        let u = cross(offset, motion) / determinant;
        (-0.001..=1.001).contains(&t)
            && (-0.001..=1.001).contains(&u)
            && ((a.z + motion.z * t) - (p.z + edge.z * u)).abs() <= crate::vmap::FLOOR_MATCH_YARDS
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy)]
    struct PilotLeg<'a> {
        destination: Vec3,
        range: f32,
        max_steps: usize,
        max_length: f32,
        environment: Option<(
            &'a crate::environment::EnvironmentTables,
            crate::environment::LocalEnvironment,
        )>,
        contact_endpoint: Option<(
            crate::detour::SurfaceIdentity,
            &'a crate::environment::EnvironmentTables,
            crate::environment::LocalEnvironment,
        )>,
    }
    impl<'a> PilotLeg<'a> {
        fn range(destination: Vec3, range: f32, max_steps: usize, max_length: f32) -> Self {
            Self {
                destination,
                range,
                max_steps,
                max_length,
                environment: None,
                contact_endpoint: None,
            }
        }
        fn environment(
            mut self,
            tables: &'a crate::environment::EnvironmentTables,
            expected: crate::environment::LocalEnvironment,
        ) -> Self {
            self.environment = Some((tables, expected));
            self
        }
        fn surface(
            mut self,
            surface: crate::detour::SurfaceIdentity,
            tables: &'a crate::environment::EnvironmentTables,
            expected: crate::environment::LocalEnvironment,
        ) -> Self {
            self.contact_endpoint = Some((surface, tables, expected));
            self
        }
    }
    // Offline pilot only. Every step uses the same checked routed ground
    // executor as production; stricter Clear-only static proof rejects even
    // a legal separating escape. A prefix or a route plan alone cannot pass.
    fn checked_entrance_pilot_path(
        controller: &MovementController,
        start: WorldPosition,
        leg: PilotLeg<'_>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Vec<WorldPosition>, String> {
        let PilotLeg {
            destination,
            range,
            max_steps,
            max_length,
            environment,
            contact_endpoint,
        } = leg;
        if cancelled() {
            return Err("deadline".into());
        }
        controller
            .validate_grounded_waypoint(start)
            .map_err(|_| "unproven_start_ground".to_owned())?;
        let plan = controller
            .plan_route_cancellable(start, destination, cancelled)
            .map_err(|_| "route_unavailable".to_owned())?;
        if plan.integrity_issue().is_some() {
            return Err("route_integrity".into());
        }
        let length = plan
            .measurements(start)
            .ok_or("route_measurement_unavailable")?
            .planned_polyline
            .three_d_yards;
        if !length.is_finite() || length > max_length {
            return Err("route_exceeds_pilot_leg_bound".into());
        }
        let probe = controller.isolated_probe(0.7);
        probe.install_route(plan, start.point);
        let revision = probe
            .installed_route_revision()
            .ok_or("route_revision_missing")?;
        let mut pose = start;
        let mut path = vec![pose];
        let mut walked = 0.0;
        for _ in 0..=max_steps {
            if cancelled() {
                return Err("deadline".into());
            }
            if let Some((tables, expected)) = environment {
                let evidence = probe.local_environment(pose, tables);
                if evidence.environment != expected || !evidence.is_fresh(Instant::now(), pose) {
                    return Err("static_environment_unconfirmed_on_leg".into());
                }
            }
            if let Some((expected_surface, tables, expected_environment)) = contact_endpoint {
                // A real checked contact can be a little below baked mesh Z.
                // Only a non-action side point may complete at exact reached
                // XY, actual checked contact, exact floor and fresh local
                // classification. Do not request vertical-only movement or
                // substitute baked Z. All prior steps were checked Clear.
                let reached_exact_xy =
                    pose.point.x == destination.x && pose.point.y == destination.y;
                if path.len() > 1 && (reached_exact_xy || pose.point.distance(destination) <= range)
                {
                    let current = probe.navigation.as_ref().and_then(|nav| {
                        nav.route_surfaces(pose.map, &[[pose.point.x, pose.point.y, pose.point.z]])
                            .into_iter()
                            .next()
                            .flatten()
                    });
                    let evidence = probe.local_environment(pose, tables);
                    let valid = pilot_exact_surface_contact(
                        expected_surface,
                        current
                            .as_ref()
                            .map(|surface| (surface.identity, surface.kind)),
                        expected_environment,
                        evidence.environment,
                        evidence.source,
                        evidence.is_fresh(Instant::now(), pose),
                    );
                    if valid {
                        return Ok(path);
                    }
                    if reached_exact_xy {
                        return Err("contact_endpoint_wrong_surface_or_environment".into());
                    }
                }
            } else if pose.point.distance(destination) <= range {
                return Ok(path);
            }
            if path.len() > max_steps {
                return Err("step_budget".into());
            }
            let step = probe
                .next_step_with_3d_arrival(pose, destination, range, LocomotionMode::Ground, true)
                .map_err(|error| {
                    let route=probe.route_snapshot();
                    eprintln!("pilot_checked_step_rejected error={error:?} pose={pose:?} destination={destination:?} cursor={:?} next_waypoint={:?} geometry={:?}",route.as_ref().and_then(|route|route.get("index")),route.as_ref().and_then(|route|route.get("waypoints")).and_then(|points|points.get(0)),probe.geometry_snapshot());
                    format!("checked_ground_step:{error:?}")
                })?
                .ok_or("mesh_arrival_without_requested_envelope")?;
            if probe.installed_route_revision() != Some(revision) {
                return Err("route_replanned".into());
            }
            if !lock_recover(&probe.geometry)
                .as_ref()
                .is_some_and(|evidence| evidence.static_clearance == Some(StaticClearance::Clear))
            {
                return Err("body_clearance_not_positive".into());
            }
            let distance = pose.point.distance(step.next);
            if !distance.is_finite() || distance <= 0.001 {
                return Err("no_checked_progress".into());
            }
            walked += distance;
            if walked > max_length {
                return Err("checked_leg_exceeds_bound".into());
            }
            pose.point = step.next;
            path.push(pose);
        }
        Err("step_budget".into())
    }

    fn pilot_exact_surface_contact(
        expected: crate::detour::SurfaceIdentity,
        actual: Option<(crate::detour::SurfaceIdentity, crate::detour::SurfaceKind)>,
        expected_environment: crate::environment::LocalEnvironment,
        environment: crate::environment::LocalEnvironment,
        source: crate::environment::EnvironmentSource,
        fresh: bool,
    ) -> bool {
        use crate::environment::{EnvironmentSource, LocalEnvironment};
        fresh
            && actual == Some((expected, crate::detour::SurfaceKind::Ground))
            && environment == expected_environment
            && environment != LocalEnvironment::Unknown
            && source != EnvironmentSource::Unknown
            && (environment != LocalEnvironment::Indoor || source == EnvironmentSource::WmoGroup)
    }

    #[test]
    fn entrance_pilot_contact_requires_exact_ground_surface_and_positive_current_environment() {
        use crate::{
            detour::{SurfaceIdentity, SurfaceKind},
            environment::{EnvironmentSource, LocalEnvironment},
        };
        let expected = SurfaceIdentity {
            map_id: 0,
            tile: [12, 13, 0],
            polygon: 1984,
        };
        let other = SurfaceIdentity {
            tile: [12, 13, 1],
            ..expected
        };
        assert!(pilot_exact_surface_contact(
            expected,
            Some((expected, SurfaceKind::Ground)),
            LocalEnvironment::Indoor,
            LocalEnvironment::Indoor,
            EnvironmentSource::WmoGroup,
            true
        ));
        assert!(!pilot_exact_surface_contact(
            expected,
            Some((other, SurfaceKind::Ground)),
            LocalEnvironment::Indoor,
            LocalEnvironment::Indoor,
            EnvironmentSource::WmoGroup,
            true
        ));
        assert!(!pilot_exact_surface_contact(
            expected,
            Some((expected, SurfaceKind::Ground)),
            LocalEnvironment::Indoor,
            LocalEnvironment::Unknown,
            EnvironmentSource::Unknown,
            true
        ));
        assert!(!pilot_exact_surface_contact(
            expected,
            Some((expected, SurfaceKind::Ground)),
            LocalEnvironment::Indoor,
            LocalEnvironment::Indoor,
            EnvironmentSource::WmoGroup,
            false
        ));
    }

    #[test]
    fn entrance_pilot_requires_actual_portal_segment_crossing_and_floor() {
        let pose = |x, y, z| WorldPosition {
            map: 0,
            point: Vec3::new(x, y, z),
            orientation: 0.,
        };
        let portal = [Vec3::new(0., -1., 0.), Vec3::new(0., 1., 0.)];
        assert!(crosses_exact_ground_portal(
            &[pose(-1., 0., 0.), pose(1., 0., 0.)],
            portal
        ));
        assert!(!crosses_exact_ground_portal(
            &[pose(-1., 2., 0.), pose(1., 2., 0.)],
            portal
        ));
        assert!(!crosses_exact_ground_portal(
            &[pose(-1., 0., 5.), pose(1., 0., 5.)],
            portal
        ));
        assert!(!crosses_exact_ground_portal(
            &[pose(0., -2., 0.), pose(0., 2., 0.)],
            portal
        ));
    }

    /// Source hashes are checked independently against the deployed DBC root
    /// before/after the ignored test, as in the existing Abbey pilot.
    fn abbey_pilot_assets() -> (MovementController, crate::environment::EnvironmentTables) {
        use crate::environment::EnvironmentTables;
        use std::collections::BTreeMap;
        #[derive(serde::Deserialize)]
        struct Catalog {
            travel_metadata: Travel,
        }
        #[derive(serde::Deserialize)]
        struct Travel {
            format_version: u32,
            source: Source,
            environment: EnvironmentTables,
        }
        #[derive(serde::Deserialize)]
        struct Source {
            kind: String,
            sha256: BTreeMap<String, String>,
        }
        let catalog_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../wow-policy/data/spell-catalog.json");
        let catalog: Catalog =
            serde_json::from_reader(std::fs::File::open(catalog_path).unwrap()).unwrap();
        assert_eq!(catalog.travel_metadata.format_version, 1);
        assert_eq!(
            catalog.travel_metadata.source.kind,
            "deployed_world_read_only"
        );
        assert!(!catalog.travel_metadata.source.sha256.is_empty());
        println!(
            "expected_dbc_sha256={:?}",
            catalog.travel_metadata.source.sha256
        );
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let c = MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap();
        (c, catalog.travel_metadata.environment)
    }

    #[test]
    #[ignore = "requires independently verified deployed DBC and current extracted MMAP/VMAP assets; offline static pilot, not proof of live entrance traversal"]
    fn abbey_entrance_pilot_uses_connected_ground_portals_and_full_checked_legs() {
        use crate::environment::{EnvironmentSource, LocalEnvironment};
        use std::collections::BTreeMap;
        let (c, environment_tables) = abbey_pilot_assets();
        let tables = &environment_tables;
        let npc = WorldPosition {
            map: 0,
            point: Vec3::new(-8902.59, -162.606, 82.0223),
            orientation: 1.9241294,
        };
        let captured_exterior_approach = WorldPosition {
            map: 0,
            point: Vec3::new(-8951.959, -136.40303, 83.41922),
            orientation: 2.8629963,
        };
        let classify = |pose| {
            let evidence = c.local_environment(pose, tables);
            evidence
                .is_fresh(Instant::now(), pose)
                .then_some((evidence.environment, evidence.source))
        };
        let npc_environment = classify(npc);
        let exterior_environment = classify(captured_exterior_approach);
        println!(
            "npc_captured_static={npc_environment:?} exterior_capture_static={exterior_environment:?}"
        );
        let local_capture = std::env::var_os("WOW_ABBEY_CAPTURE2")
            .and_then(|path| {
                let samples = read_manual_abbey_samples(&std::path::PathBuf::from(path));
                (samples.len() == 51)
                    .then(|| {
                        samples
                            .into_iter()
                            .find(|sample| sample.unix_ms == 1798166953645)
                    })
                    .flatten()
            })
            .and_then(|sample| project_manual_abbey_sample(&c, sample).ok())
            .filter(|&pose| classify(pose).map(|e| e.0) == Some(LocalEnvironment::Outdoor));
        println!(
            "independent local captured exterior approach={local_capture:?} (client hint only)"
        );
        let started = Instant::now();
        let cancelled = || started.elapsed() >= Duration::from_secs(90);
        let navigation = c.navigation.as_ref().unwrap();
        let survey = navigation
            .local_ground_portals(npc, 80., &cancelled)
            .unwrap();
        let mut counts = BTreeMap::<String, usize>::new();
        let mut fully_verified = 0;
        let mut local_verified = 0;
        let mut crossing_verified = 0;
        let mut sampled = 0;
        let mut incomplete = !survey.complete;
        for portal in &survey.portals {
            if cancelled() {
                incomplete = true;
                break;
            }
            sampled += 1;
            let side_points = portal
                .sides
                .map(|pose| [pose.point.x, pose.point.y, pose.point.z]);
            let observed_surfaces = navigation.route_surfaces(npc.map, &side_points);
            if observed_surfaces.len() != 2
                || observed_surfaces
                    .iter()
                    .zip(portal.surfaces)
                    .any(|(surface, expected)| {
                        surface.as_ref().is_none_or(|surface| {
                            surface.identity != expected
                                || surface.kind != crate::detour::SurfaceKind::Ground
                        })
                    })
            {
                *counts
                    .entry("adjacent_floor_projection_ambiguous".into())
                    .or_default() += 1;
                continue;
            }
            let left = classify(portal.sides[0]);
            let right = classify(portal.sides[1]);
            let (outside, inside) = match (left, right) {
                (
                    Some((LocalEnvironment::Outdoor, _)),
                    Some((LocalEnvironment::Indoor, EnvironmentSource::WmoGroup)),
                ) => (portal.sides[0], portal.sides[1]),
                (
                    Some((LocalEnvironment::Indoor, EnvironmentSource::WmoGroup)),
                    Some((LocalEnvironment::Outdoor, _)),
                ) => (portal.sides[1], portal.sides[0]),
                (None, _) | (_, None) => {
                    *counts.entry("unknown_side".into()).or_default() += 1;
                    continue;
                }
                _ => {
                    *counts
                        .entry("not_verified_outdoor_to_indoor".into())
                        .or_default() += 1;
                    continue;
                }
            };
            println!(
                "positive_static_split outside={outside:?} inside={inside:?} boundary={:?} surfaces={:?}",
                portal.boundary, portal.surfaces
            );
            let outside_index = usize::from(outside != portal.sides[0]);
            let inside_index = 1 - outside_index;
            let crossing = checked_entrance_pilot_path(
                &c,
                outside,
                PilotLeg::range(inside.point, 0.1, 12, 6.).surface(
                    portal.surfaces[inside_index],
                    tables,
                    LocalEnvironment::Indoor,
                ),
                &cancelled,
            );
            let crossing = match crossing {
                Ok(path)
                    if crosses_exact_ground_portal(&path, portal.boundary)
                        && path.last().copied().and_then(classify).is_some_and(
                            |(environment, source)| {
                                environment == LocalEnvironment::Indoor
                                    && source == EnvironmentSource::WmoGroup
                            },
                        ) =>
                {
                    path
                }
                Ok(_) => {
                    *counts.entry("different_crossing".into()).or_default() += 1;
                    continue;
                }
                Err(reason) => {
                    *counts.entry(format!("crossing:{reason}")).or_default() += 1;
                    continue;
                }
            };
            crossing_verified += 1;
            println!(
                "checked_short_crossing outside={outside:?} inside={inside:?} boundary={:?} surfaces={:?} steps={} (static only)",
                portal.boundary,
                portal.surfaces,
                crossing.len() - 1
            );
            if npc_environment.map(|e| e.0) != Some(LocalEnvironment::Indoor)
                || exterior_environment.map(|e| e.0) != Some(LocalEnvironment::Outdoor)
            {
                *counts
                    .entry("captured_leg_environment_unconfirmed".into())
                    .or_default() += 1;
                continue;
            }
            // Independent short crossing above screened the canonical pair;
            // full proof must be a contiguous sequence starting at each
            // preceding leg's actual checked endpoint, never a snap across
            // even its small arrival envelope.
            let exact_surface = |pose: WorldPosition, expected| {
                navigation
                    .route_surfaces(pose.map, &[[pose.point.x, pose.point.y, pose.point.z]])
                    .first()
                    .and_then(Option::as_ref)
                    .is_some_and(|surface| {
                        surface.identity == expected
                            && surface.kind == crate::detour::SurfaceKind::Ground
                    })
            };
            let (approach, local_only) = match checked_entrance_pilot_path(
                &c,
                captured_exterior_approach,
                PilotLeg::range(outside.point, 0.1, 300, 210.)
                    .environment(tables, LocalEnvironment::Outdoor)
                    .surface(
                        portal.surfaces[outside_index],
                        tables,
                        LocalEnvironment::Outdoor,
                    ),
                &cancelled,
            ) {
                Ok(path) => (path, false),
                Err(reason) => {
                    *counts.entry(format!("exterior:{reason}")).or_default() += 1;
                    let Some(sample) =
                        local_capture.filter(|sample| sample.point.distance(outside.point) <= 12.)
                    else {
                        continue;
                    };
                    match checked_entrance_pilot_path(
                        &c,
                        sample,
                        PilotLeg::range(outside.point, 0.1, 32, 12.)
                            .environment(tables, LocalEnvironment::Outdoor)
                            .surface(
                                portal.surfaces[outside_index],
                                tables,
                                LocalEnvironment::Outdoor,
                            ),
                        &cancelled,
                    ) {
                        Ok(path) => (path, true),
                        Err(reason) => {
                            *counts
                                .entry(format!("local_exterior:{reason}"))
                                .or_default() += 1;
                            continue;
                        }
                    }
                }
            };
            let actual_outside = *approach.last().expect("checked path has origin");
            if classify(actual_outside).map(|e| e.0) != Some(LocalEnvironment::Outdoor)
                || !exact_surface(actual_outside, portal.surfaces[outside_index])
            {
                *counts
                    .entry("exterior_endpoint_not_exact_positive_floor".into())
                    .or_default() += 1;
                continue;
            }
            let crossing = checked_entrance_pilot_path(
                &c,
                actual_outside,
                PilotLeg::range(inside.point, 0.1, 12, 6.).surface(
                    portal.surfaces[inside_index],
                    tables,
                    LocalEnvironment::Indoor,
                ),
                &cancelled,
            );
            let crossing = match crossing {
                Ok(path) if crosses_exact_ground_portal(&path, portal.boundary) => path,
                Ok(_) => {
                    *counts
                        .entry("contiguous_crossing_differs".into())
                        .or_default() += 1;
                    continue;
                }
                Err(reason) => {
                    *counts
                        .entry(format!("contiguous_crossing:{reason}"))
                        .or_default() += 1;
                    continue;
                }
            };
            let actual_inside = *crossing.last().expect("checked crossing has origin");
            if classify(actual_inside)
                != Some((LocalEnvironment::Indoor, EnvironmentSource::WmoGroup))
                || !exact_surface(actual_inside, portal.surfaces[inside_index])
            {
                *counts
                    .entry("interior_endpoint_not_exact_positive_floor".into())
                    .or_default() += 1;
                continue;
            }
            let interior = checked_entrance_pilot_path(
                &c,
                actual_inside,
                PilotLeg::range(npc.point, 4., 128, 90.)
                    .environment(tables, LocalEnvironment::Indoor),
                &cancelled,
            );
            let interior = match interior {
                Ok(path) => path,
                Err(reason) => {
                    *counts.entry(format!("interior:{reason}")).or_default() += 1;
                    continue;
                }
            };
            assert_eq!(approach.last(), crossing.first());
            assert_eq!(crossing.last(), interior.first());
            if !survey.assets_current()
                || classify(actual_outside).map(|e| e.0) != Some(LocalEnvironment::Outdoor)
                || classify(actual_inside).map(|e| e.0) != Some(LocalEnvironment::Indoor)
            {
                *counts
                    .entry("assets_or_classification_changed".into())
                    .or_default() += 1;
                continue;
            }
            if local_only {
                local_verified += 1;
            } else {
                fully_verified += 1;
            }
            println!(
                "STATIC_PILOT_VERIFIED local_exterior_only={local_only} actual_approach_start={:?} contiguous_outside={actual_outside:?} contiguous_inside={actual_inside:?} surfaces={:?} exterior_steps={} crossing_steps={} interior_steps={} npc_envelope=4yd endpoint={:?}",
                approach.first(),
                portal.surfaces,
                approach.len() - 1,
                crossing.len() - 1,
                interior.len() - 1,
                interior.last()
            );
        }
        if cancelled() {
            incomplete = true;
        }
        assert!(
            survey.assets_current(),
            "pilot MMAP assets changed; no accepted evidence"
        );
        println!(
            "Abbey pilot tiles={:?} local_portals={} sampled={sampled} short_crossings_verified={crossing_verified} full_west_static_candidates={fully_verified} local_exterior_static_candidates={local_verified} incomplete={incomplete} rejection_counts={counts:?}",
            survey.tile_names,
            survey.portals.len()
        );
        println!(
            "asset_scope=MMAP enumerated window identities unchanged; local terrain/VMAP floor and body checks used current assets at each sample; not an atomic whole-dataset snapshot"
        );
        // A zero-result or partial survey is truthful evidence of this bounded
        // pilot only. It is not a catalog entry or proof that no door exists.
    }

    #[derive(Clone, Copy, Debug)]
    struct ManualAbbeySample {
        unix_ms: u64,
        position: WorldPosition,
    }

    fn read_manual_abbey_samples(path: &std::path::Path) -> Vec<ManualAbbeySample> {
        use std::io::BufRead;
        let file = std::fs::File::open(path).unwrap();
        std::io::BufReader::new(file)
            .lines()
            .map_while(Result::ok)
            .filter_map(|line| {
                let row: serde_json::Value = serde_json::from_str(&line).ok()?;
                if row["event"] != "position"
                    || row["source"] != "client_movement"
                    || row["mover"].as_u64() != Some(3173)
                    || row["map"].as_u64() != Some(0)
                {
                    return None;
                }
                Some(ManualAbbeySample {
                    unix_ms: row["unix_ms"].as_u64()?,
                    position: WorldPosition {
                        map: 0,
                        point: Vec3::new(
                            row["x"].as_f64()? as f32,
                            row["y"].as_f64()? as f32,
                            row["z"].as_f64()? as f32,
                        ),
                        orientation: row["orientation"].as_f64()? as f32,
                    },
                })
            })
            .collect()
    }

    fn project_manual_abbey_sample(
        c: &MovementController,
        sample: ManualAbbeySample,
    ) -> Result<WorldPosition, String> {
        c.validate_grounded_waypoint(sample.position)
            .map_err(|error| format!("raw_hint_ground_projection:{error:?}"))?;
        let projected = c
            .project_grounded_waypoint(sample.position)
            .map_err(|error| format!("raw_hint_projection:{error:?}"))?;
        println!(
            "manual_client_hint unix_ms={} raw={:?} projected={projected:?} (no server traversal proof)",
            sample.unix_ms, sample.position
        );
        Ok(projected)
    }

    #[test]
    #[ignore = "requires verified deployed assets and authorized capture2; one bounded local static candidate only"]
    fn abbey_exact_captured_exterior_contact_to_npc() {
        use crate::environment::{EnvironmentSource, LocalEnvironment};
        let (c, tables) = abbey_pilot_assets();
        let path = std::path::PathBuf::from(std::env::var_os("WOW_ABBEY_CAPTURE2").unwrap());
        let samples = read_manual_abbey_samples(&path);
        assert_eq!(samples.len(), 51);
        let sample = |timestamp| {
            samples
                .iter()
                .find(|s| s.unix_ms == timestamp)
                .copied()
                .unwrap()
        };
        let npc = WorldPosition {
            map: 0,
            point: Vec3::new(-8902.59, -162.606, 82.0223),
            orientation: 1.9241294,
        };
        let started = Instant::now();
        let cancelled = || started.elapsed() >= Duration::from_secs(90);
        let nav = c.navigation.as_ref().unwrap();
        let survey = nav.local_ground_portals(npc, 80., &cancelled).unwrap();
        let result = (|| -> Result<(), String> {
            let portal = survey
                .portals
                .iter()
                .find(|portal| {
                    portal
                        .surfaces
                        .iter()
                        .all(|surface| surface.tile == [12, 13, 0])
                        && portal
                            .surfaces
                            .iter()
                            .any(|surface| surface.polygon == 1983)
                        && portal
                            .surfaces
                            .iter()
                            .any(|surface| surface.polygon == 1984)
                })
                .ok_or("exact captured portal unavailable")?;
            let outside_index = usize::from(portal.surfaces[0].polygon != 1983);
            let inside_index = 1 - outside_index;
            let classify = |pose| {
                let evidence = c.local_environment(pose, &tables);
                evidence
                    .is_fresh(Instant::now(), pose)
                    .then_some((evidence.environment, evidence.source))
            };
            let surface = |pose: WorldPosition| {
                nav.route_surfaces(pose.map, &[[pose.point.x, pose.point.y, pose.point.z]])
                    .into_iter()
                    .next()
                    .flatten()
                    .filter(|surface| surface.kind == crate::detour::SurfaceKind::Ground)
                    .map(|surface| surface.identity)
            };
            let start = project_manual_abbey_sample(&c, sample(1798166953645))?;
            let goal = project_manual_abbey_sample(&c, sample(1798166954147))?;
            let approach = checked_entrance_pilot_path(
                &c,
                start,
                PilotLeg::range(goal.point, INTERMEDIATE_WAYPOINT_RANGE, 24, 10.)
                    .environment(&tables, LocalEnvironment::Outdoor),
                &cancelled,
            )
            .map_err(|reason| format!("captured_exterior:{reason}"))?;
            let outside = *approach.last().unwrap();
            println!(
                "actual_exterior_contact={outside:?} class={:?} surface={:?} checked_steps={}",
                classify(outside),
                surface(outside),
                approach.len() - 1
            );
            if approach.len() != 6 || outside.point != Vec3::new(-8909.94, -143.62091, 81.95021) {
                return Err("captured exterior replay differs from prior checked contact".into());
            }
            if classify(outside) != Some((LocalEnvironment::Outdoor, EnvironmentSource::WmoGroup)) {
                return Err("exterior contact lacks fresh positive local classification".into());
            }
            let connector = if surface(outside) == Some(portal.surfaces[outside_index]) {
                vec![outside]
            } else {
                checked_entrance_pilot_path(
                    &c,
                    outside,
                    PilotLeg::range(portal.sides[outside_index].point, 0.1, 12, 6.)
                        .environment(&tables, LocalEnvironment::Outdoor)
                        .surface(
                            portal.surfaces[outside_index],
                            &tables,
                            LocalEnvironment::Outdoor,
                        ),
                    &cancelled,
                )
                .map_err(|reason| format!("exterior_connector:{reason}"))?
            };
            let actual_outside = *connector.last().unwrap();
            println!(
                "actual_portal_exterior={actual_outside:?} class={:?} surface={:?} checked_connector_steps={}",
                classify(actual_outside),
                surface(actual_outside),
                connector.len() - 1
            );
            if surface(actual_outside) != Some(portal.surfaces[outside_index])
                || classify(actual_outside).map(|e| e.0) != Some(LocalEnvironment::Outdoor)
            {
                return Err("wrong exterior portal floor or class".into());
            }
            let crossing = checked_entrance_pilot_path(
                &c,
                actual_outside,
                PilotLeg::range(portal.sides[inside_index].point, 0.1, 12, 6.).surface(
                    portal.surfaces[inside_index],
                    &tables,
                    LocalEnvironment::Indoor,
                ),
                &cancelled,
            )
            .map_err(|reason| format!("crossing:{reason}"))?;
            let actual_inside = *crossing.last().unwrap();
            println!(
                "actual_interior_contact={actual_inside:?} class={:?} surface={:?} checked_crossing_steps={}",
                classify(actual_inside),
                surface(actual_inside),
                crossing.len() - 1
            );
            if !crosses_exact_ground_portal(&crossing, portal.boundary)
                || surface(actual_inside) != Some(portal.surfaces[inside_index])
                || classify(actual_inside)
                    != Some((LocalEnvironment::Indoor, EnvironmentSource::WmoGroup))
            {
                return Err("wrong exact portal crossing or interior contact".into());
            }
            let interior = checked_entrance_pilot_path(
                &c,
                actual_inside,
                PilotLeg::range(npc.point, 4., 128, 90.)
                    .environment(&tables, LocalEnvironment::Indoor),
                &cancelled,
            )
            .map_err(|reason| format!("interior:{reason}"))?;
            assert_eq!(approach.last(), connector.first());
            assert_eq!(connector.last(), crossing.first());
            assert_eq!(crossing.last(), interior.first());
            println!(
                "STATIC_LOCAL_CAPTURE_CANDIDATE_VERIFIED npc_envelope=4yd endpoint={:?} steps={} (offline local static only, not long approach or server traversal)",
                interior.last(),
                interior.len() - 1
            );
            Ok(())
        })();
        assert!(
            survey.assets_current(),
            "MMAP identities changed, no accepted proof"
        );
        println!(
            "asset_scope=MMAP window identities unchanged; current local VMAP/terrain checks; not atomic whole-dataset snapshot; bounded_candidate_result={result:?}"
        );
    }

    #[test]
    #[ignore = "requires independently verified deployed DBC/MMAP/VMAP and two authorized local manual position captures; offline static replay only"]
    fn abbey_manual_capture_contiguous_checked_replay_and_automatic_comparison() {
        use crate::environment::{EnvironmentSource, LocalEnvironment};
        let (c, tables) = abbey_pilot_assets();
        let capture1 = std::path::PathBuf::from(std::env::var_os("WOW_ABBEY_CAPTURE1").unwrap());
        let capture2 = std::path::PathBuf::from(std::env::var_os("WOW_ABBEY_CAPTURE2").unwrap());
        let first = read_manual_abbey_samples(&capture1);
        let second = read_manual_abbey_samples(&capture2);
        assert_eq!(first.len(), 106);
        assert_eq!(second.len(), 51);
        let ordered = &second[..24];
        assert_eq!(ordered[0].unix_ms, 1798166945111);
        assert_eq!(ordered[23].unix_ms, 1798166956656);
        assert!(
            ordered
                .windows(2)
                .all(|pair| pair[0].unix_ms <= pair[1].unix_ms)
        );
        let npc = WorldPosition {
            map: 0,
            point: Vec3::new(-8902.59, -162.606, 82.0223),
            orientation: 1.9241294,
        };
        let classify = |pose| {
            let evidence = c.local_environment(pose, &tables);
            evidence
                .is_fresh(Instant::now(), pose)
                .then_some((evidence.environment, evidence.source))
        };
        let length = |path: &[WorldPosition]| {
            path.windows(2)
                .map(|pair| pair[0].point.distance(pair[1].point))
                .sum::<f32>()
        };
        let raw_length = ordered
            .windows(2)
            .map(|pair| pair[0].position.point.distance(pair[1].position.point))
            .sum::<f32>();
        println!(
            "manual trace provenance=client_movement only; samples={} raw_polyline_yards={raw_length} raw_chord_yards={} raw_max_gap={}",
            ordered.len(),
            ordered[0]
                .position
                .point
                .distance(ordered[23].position.point),
            ordered
                .windows(2)
                .map(|pair| pair[0].position.point.distance(pair[1].position.point))
                .fold(0.0f32, f32::max)
        );
        let started = Instant::now();
        let cancelled = || started.elapsed() >= Duration::from_secs(90);
        // Repeated local doorway spans from both separate client captures.
        // Each proof is independent; it does not fill a failed full replay gap.
        for (samples, from_ms, to_ms) in [
            (&first, 1798166786694, 1798166787234),
            (&second, 1798166953645, 1798166954147),
        ] {
            let a = samples
                .iter()
                .find(|s| s.unix_ms == from_ms)
                .copied()
                .unwrap();
            let b = samples
                .iter()
                .find(|s| s.unix_ms == to_ms)
                .copied()
                .unwrap();
            let replay = project_manual_abbey_sample(&c, a).and_then(|start| {
                project_manual_abbey_sample(&c, b).and_then(|goal| {
                    checked_entrance_pilot_path(
                        &c,
                        start,
                        PilotLeg::range(goal.point, INTERMEDIATE_WAYPOINT_RANGE, 24, 10.),
                        &cancelled,
                    )
                })
            });
            match replay {
                Ok(path) => {
                    let evidence = path
                        .iter()
                        .copied()
                        .map(|pose| (pose, classify(pose)))
                        .collect::<Vec<_>>();
                    println!(
                        "independent_doorway_span {from_ms}->{to_ms} checked_path={evidence:?}"
                    );
                }
                Err(reason) => {
                    println!("independent_doorway_span {from_ms}->{to_ms} rejected={reason}")
                }
            }
        }
        // Exact captured automatic run1798166529006-79089 movement2 seq143
        // grounded segment, not a fresh guessed route. Static support can be
        // clear while the existing swept body check rejects the fence.
        let blocked_from = WorldPosition {
            map: 0,
            point: Vec3::new(-8932.833, -171.81973, 80.822014),
            orientation: -0.5641783,
        };
        let blocked_to = Vec3::new(-8933.1045, -172.46478, 80.8263);
        let negative = c.validate_local_geometry(
            c.navigation.as_ref().unwrap(),
            blocked_from,
            MovementStep {
                next: blocked_to,
                ground_heights: None,
                remaining: blocked_from.point.distance(blocked_to),
                remaining_basis: RouteDistanceBasis::ThreeD,
                remaining_target: blocked_to,
            },
        );
        let evidence = c.geometry_snapshot().unwrap();
        println!("captured_fence_negative result={negative:?} evidence={evidence}");
        assert_eq!(negative, Err(NavigationError::LocalGeometryBlocked));
        assert_eq!(evidence["static_blocker"], "Elwynnstonefence.m2.vmo");

        // Both comparison routes start at exactly the same projected client
        // hint and target the same captured NPC's normal 4yd approach envelope.
        let Ok(start) = project_manual_abbey_sample(&c, ordered[0]) else {
            println!("manual replay unavailable: start projection unknown");
            return;
        };
        let mut path = vec![start];
        let mut failure = None;
        let mut completed = false;
        for (index, sample) in ordered.iter().copied().enumerate().skip(1) {
            if cancelled() {
                failure = Some("deadline".to_owned());
                break;
            }
            let goal = match project_manual_abbey_sample(&c, sample) {
                Ok(goal) => goal,
                Err(reason) => {
                    failure = Some(format!("sample{index}:{reason}"));
                    break;
                }
            };
            let actual = *path.last().unwrap();
            // Existing intermediate tolerance, not an action range or a
            // teleport. The next leg begins at the actual previous endpoint.
            match checked_entrance_pilot_path(
                &c,
                actual,
                PilotLeg::range(goal.point, INTERMEDIATE_WAYPOINT_RANGE, 32, 12.),
                &cancelled,
            ) {
                Ok(leg) => {
                    assert_eq!(leg.first(), path.last());
                    for pose in leg.into_iter().skip(1) {
                        path.push(pose);
                        if pose.point.distance(npc.point) <= 4. {
                            completed = true;
                            break;
                        }
                    }
                    if completed {
                        break;
                    }
                }
                Err(reason) => {
                    failure = Some(format!("sample{index}:{reason}"));
                    break;
                }
            }
        }
        if failure.is_none() && !completed {
            let actual = *path.last().unwrap();
            match checked_entrance_pilot_path(
                &c,
                actual,
                PilotLeg::range(npc.point, 4., 32, 12.),
                &cancelled,
            ) {
                Ok(leg) => {
                    assert_eq!(leg.first(), path.last());
                    path.extend(leg.into_iter().skip(1));
                    completed = path.last().unwrap().point.distance(npc.point) <= 4.;
                }
                Err(reason) => failure = Some(format!("true_npc_envelope:{reason}")),
            }
        }
        let mut transitions = Vec::new();
        let mut unknown = 0;
        let mut last = None;
        for &pose in &path {
            if cancelled() {
                unknown += 1;
                last = None;
                continue;
            }
            let current = classify(pose);
            if current.is_none() {
                unknown += 1;
            }
            if let (
                Some((before, Some((LocalEnvironment::Outdoor, _)))),
                Some((LocalEnvironment::Indoor, EnvironmentSource::WmoGroup)),
            ) = (last, current)
            {
                transitions.push((before, pose));
            }
            last = Some((pose, current));
        }
        let ingress = completed
            && failure.is_none()
            && unknown == 0
            && !transitions.is_empty()
            && classify(start).is_some_and(|e| e.0 == LocalEnvironment::Outdoor)
            && path
                .last()
                .copied()
                .and_then(classify)
                .is_some_and(|e| e.0 == LocalEnvironment::Indoor);
        println!(
            "manual contiguous checked_steps={} static_path_yards={} reached_true_4yd_envelope={} failure={failure:?} unknown_environment_samples={unknown} checked_outdoor_to_indoor_steps={transitions:?} full_static_ingress_verified={ingress}",
            path.len() - 1,
            length(&path),
            completed
        );
        // An independent raw planner control with matching start/goal/range,
        // not the exact historic runtime auto route with different endpoints.
        let auto = checked_entrance_pilot_path(
            &c,
            start,
            PilotLeg::range(npc.point, 4., 320, 224.),
            &cancelled,
        );
        match auto {
            Ok(path) => println!(
                "automatic_matched_static_control checked_path_yards={} steps={} reached_true_4yd_envelope=true",
                length(&path),
                path.len() - 1
            ),
            Err(reason) => println!("automatic_matched_static_control failed={reason}"),
        }
        // Results are local static proof only, never server traversal or a
        // generated route hint. No partial/unknown path approves an entrance.
    }

    #[test]
    fn configured_vmaps_root_is_distinct_from_standalone_default() {
        let root = std::env::temp_dir().join(format!(
            "wow-nav-roots-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let terrain_root = root.join("terrain");
        let mesh_root = root.join("mesh");
        let floor_root = root.join("collision");
        for directory in [&terrain_root, &mesh_root, &floor_root] {
            std::fs::create_dir_all(directory).unwrap();
        }
        let terrain = TerrainSampler::new(&terrain_root).unwrap();
        let explicit =
            MovementController::new_with_mmaps_and_vmaps(terrain.clone(), &mesh_root, &floor_root)
                .unwrap();
        assert_eq!(explicit.vmaps_dir, floor_root);
        let legacy = MovementController::new_with_mmaps(terrain.clone(), &mesh_root).unwrap();
        assert_eq!(legacy.vmaps_dir, root.join("vmaps"));
        assert!(matches!(
            MovementController::new_with_mmaps_and_vmaps(terrain, &mesh_root, root.join("missing")),
            Err(NavigationError::MissingNavigationData)
        ));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn route_integrity_rejects_loops_and_exact_retracing_but_keeps_real_detours() {
        let a = Vec3::new(0., 0., 0.);
        let b = Vec3::new(4., 0., 0.);
        let c = Vec3::new(4., 5., 0.);
        let cases = [
            (vec![a, b, a], Some("route_revisits_point")),
            (
                vec![a, b, Vec3::new(2., 0., 0.)],
                Some("route_retraces_segment"),
            ),
            (vec![a, b, c, a], Some("route_revisits_point")),
            (vec![a, a, b, c], None),
            (vec![a, b, c, Vec3::new(0., 5., 0.)], None),
            (vec![a, b, Vec3::new(0., 0., 4.)], None),
            (
                vec![a, Vec3::new(f32::NAN, 0., 0.)],
                Some("route_nonfinite"),
            ),
        ];
        for (points, expected) in cases {
            let surfaces = vec![None; points.len()];
            let plan = planned_route(1, *points.last().unwrap(), points, surfaces).unwrap();
            assert_eq!(plan.integrity_issue(), expected);
        }
    }

    #[test]
    fn route_integrity_preserves_stair_switchbacks_and_floor_landings() {
        // Synthetic staircase: two flights turn back above the lower landing.
        // Its XY trace overlaps, but the actual 3D points do not.
        let stairs = vec![
            Vec3::new(0., 0., 0.),
            Vec3::new(1., 0., 0.5),
            Vec3::new(2., 0., 1.),
            Vec3::new(2., 1., 1.),
            Vec3::new(1., 1., 1.5),
            Vec3::new(0., 1., 2.),
            Vec3::new(0., 0., 2.),
        ];
        let plan = planned_route(1, stairs[6], stairs.clone(), vec![None; stairs.len()]).unwrap();
        assert_eq!(plan.integrity_issue(), None);

        // A true return to the same three-dimensional landing is still a loop.
        let mut retraced = stairs;
        retraced.push(retraced[0]);
        let plan =
            planned_route(1, retraced[0], retraced.clone(), vec![None; retraced.len()]).unwrap();
        assert_eq!(plan.integrity_issue(), Some("route_revisits_point"));
    }

    #[test]
    fn accepted_route_can_run_out_of_steps_before_the_owned_destination() {
        let directory = std::env::temp_dir();
        let terrain = TerrainSampler::new(&directory).unwrap();
        let controller = MovementController::new_with_mmaps(terrain, &directory).unwrap();
        let observed = WorldPosition {
            map: 1,
            ..Default::default()
        };
        let destination = Vec3::new(1.25, 0.0, 0.0);
        let projected_endpoint = observed.point;
        let plan = planned_route(
            observed.map,
            destination,
            vec![Vec3::new(-2.0, 0.0, 0.0), projected_endpoint],
            vec![None, None],
        )
        .unwrap();
        controller.install_route(plan, observed.point);
        assert!(controller.route_is_ready(observed, destination));
        assert!(observed.point.distance(destination) > 0.5);
        assert!(
            controller
                .next_step_with_3d_arrival(observed, destination, 0.5, LocomotionMode::Ground, true)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn matching_failed_corridor_is_not_reused_but_unrelated_route_survives() {
        let controller =
            MovementController::new(TerrainSampler::new(std::env::temp_dir()).unwrap());
        let player = WorldPosition {
            map: 1,
            ..Default::default()
        };
        let destination = Vec3::new(10., 0., 0.);
        let plan = planned_route(
            1,
            destination,
            vec![player.point, Vec3::new(5., 0., 0.), destination],
            vec![None; 3],
        )
        .unwrap();
        controller.install_route(plan.clone(), player.point);
        let revision = controller.route_snapshot().unwrap()["revision"].clone();
        assert!(!controller.invalidate_matching_route(player, Vec3::new(0., 10., 0.)));
        assert!(
            !controller.invalidate_matching_route(WorldPosition { map: 2, ..player }, destination)
        );
        assert!(controller.route_is_ready(player, destination));
        assert!(controller.invalidate_matching_route(player, destination));
        assert!(!controller.route_is_ready(player, destination));
        assert!(controller.route_snapshot().is_none());
        controller.install_route(plan, player.point);
        assert_ne!(controller.route_snapshot().unwrap()["revision"], revision);
    }

    #[test]
    fn local_route_arc_rejects_ambiguous_floor_and_preserves_unrelated_revision_on_correction() {
        let maps_dir = std::env::temp_dir().join(format!(
            "wow-controller-arc-correction-{}",
            std::process::id()
        ));
        std::fs::create_dir(&maps_dir).unwrap();
        let c = MovementController::new(TerrainSampler::new(&maps_dir).unwrap());
        let independent = MovementController::new(TerrainSampler::new(&maps_dir).unwrap());
        let pose = WorldPosition {
            map: 1,
            point: Vec3::new(0., 0., 0.),
            orientation: 0.,
        };
        let points = vec![
            pose.point,
            Vec3::new(3., 0., 0.),
            Vec3::new(3., 3., 0.),
            Vec3::new(6., 3., 0.),
        ];
        let goal = points[3];
        let plan = planned_route(1, goal, points, vec![None; 4]).unwrap();
        c.install_route(plan.clone(), pose.point);
        independent.install_route(plan, pose.point);
        let revision = c.installed_route_revision().unwrap();
        let progressed = WorldPosition {
            point: Vec3::new(3., 2.5, 0.),
            ..pose
        };
        c.advance_route_cursor(Vec3::new(3., 0., 0.));
        c.advance_route_cursor(progressed.point);
        let forward = c.route_arc_position(progressed, goal, revision).unwrap();
        assert_eq!(forward.cursor_index, 3);
        assert!((forward.arc_from_plan_start_three_d_yards - 5.5).abs() < 0.01);
        let corrected = WorldPosition {
            point: Vec3::new(2.5, 0., 0.),
            ..pose
        };
        let behind = c.route_arc_position(corrected, goal, revision).unwrap();
        assert!(behind.segment_index < forward.segment_index);
        assert_eq!(behind.arc_from_plan_start_three_d_yards, 2.5);
        let saved = c.route_snapshot();
        assert_eq!(
            c.rebase_route_after_correction(corrected, goal, revision + 1, 0.7, 0., true),
            RouteCorrectionOutcome::NotCurrent
        );
        assert_eq!(c.route_snapshot(), saved);
        // No MMAP/VMAP evidence in this synthetic fixture: never rebase blindly.
        assert_eq!(
            c.rebase_route_after_correction(corrected, goal, revision, 0.7, 0., true),
            RouteCorrectionOutcome::Invalidated
        );
        assert!(c.route_snapshot().is_none());
        assert!(independent.route_snapshot().is_some());
        let rev = independent.installed_route_revision().unwrap();
        let distant = WorldPosition {
            point: Vec3::new(100., 0., 0.),
            ..pose
        };
        assert_eq!(
            independent.rebase_route_after_correction(distant, goal, rev, 0.7, 0., true),
            RouteCorrectionOutcome::Invalidated
        );
        // Parallel near paths must not choose a convenient distant arc.
        let parallel = vec![
            pose.point,
            Vec3::new(4., 0., 0.),
            Vec3::new(4., 0.5, 0.),
            Vec3::new(0., 0.5, 0.),
        ];
        let end = *parallel.last().unwrap();
        let between = WorldPosition {
            point: Vec3::new(2., 0.25, 0.),
            ..pose
        };
        c.install_route(
            planned_route(1, end, parallel, vec![None; 4]).unwrap(),
            between.point,
        );
        let rev = c.installed_route_revision().unwrap();
        assert!(c.route_arc_position(between, end, rev).is_none());
        assert!(
            c.route_arc_position(
                WorldPosition {
                    point: Vec3::new(2., 0.25, 4.),
                    ..pose
                },
                end,
                rev
            )
            .is_none()
        );
        assert!(
            c.route_arc_position(WorldPosition { map: 2, ..between }, end, rev)
                .is_none()
        );
        std::fs::remove_dir(maps_dir).unwrap();
    }

    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn recorded_open_route_rebases_corrected_pose_with_checked_connector() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let c = MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap()
        .with_maximum_step(0.7);
        let origin = WorldPosition {
            map: 0,
            point: Vec3::new(-8908.877, -133.393_98, 80.496_38),
            orientation: 4.143_132_7,
        };
        let goal = Vec3::new(-8947.64, -132.319, 83.7199);
        let plan = c.plan_route_cancellable(origin, goal, &|| false).unwrap();
        c.install_route(plan, origin.point);
        let rev = c.installed_route_revision().unwrap();
        let mut projected = origin;
        for _ in 0..4 {
            let step = c
                .next_step(projected, goal, 5., LocomotionMode::Ground)
                .unwrap()
                .unwrap();
            projected.point = step.next;
        }
        let before = c.route_snapshot().unwrap();
        let outcome = c.rebase_route_after_correction(origin, goal, rev, 0.7, 5., true);
        assert_eq!(outcome, RouteCorrectionOutcome::Rebased);
        let after = c.route_snapshot().unwrap();
        assert_eq!(after["revision"], rev);
        assert!(after["index"].as_u64().unwrap() < before["index"].as_u64().unwrap());
        assert!(
            c.next_step(origin, goal, 5., LocomotionMode::Ground)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn route_distance_measurements_keep_actual_endpoints_and_cursor_estimate_separate() {
        let maps_dir = std::env::temp_dir().join(format!(
            "wow-controller-route-distance-{}",
            std::process::id()
        ));
        std::fs::create_dir(&maps_dir).unwrap();
        let controller = MovementController::new(TerrainSampler::new(&maps_dir).unwrap());
        let pose = WorldPosition {
            map: 1,
            point: Vec3::new(-1., 0., 0.),
            orientation: 0.,
        };
        let goal = Vec3::new(7., 0., 4.);
        let points = vec![
            Vec3::new(0., 0., 0.),
            Vec3::new(3., 0., 4.),
            Vec3::new(6., 0., 4.),
        ];
        let plan = planned_route(1, goal, points.clone(), vec![None; 3]).unwrap();
        let m = plan.measurements(pose).unwrap();
        assert_eq!(m.actual_endpoint, points[2]);
        assert_eq!(
            m.planned_polyline,
            RouteDistance {
                planar_yards: 6.,
                three_d_yards: 8.
            }
        );
        assert_eq!(m.direct_plan_endpoints.planar_yards, 6.);
        assert!(m.direct_plan_endpoints.three_d_yards < m.planned_polyline.three_d_yards);
        assert_eq!(m.observed_origin_gap_unvalidated.three_d_yards, 1.);
        assert_eq!(m.requested_target_gap_unvalidated.three_d_yards, 1.);
        assert!(
            plan.measurements(WorldPosition { map: 2, ..pose })
                .is_none()
        );
        assert!(controller.remaining_route_estimate(pose, goal).is_none());
        controller.install_route(plan, pose.point);
        controller.advance_route_cursor(points[1]);
        let current = WorldPosition {
            point: points[1],
            ..pose
        };
        let snapshot = controller.route_snapshot();
        let remaining = controller.remaining_route_estimate(current, goal).unwrap();
        assert_eq!(remaining.cursor_index, 2);
        assert_eq!(remaining.remaining_path_estimate.three_d_yards, 3.);
        assert_eq!(remaining.planned_corridor_after_waypoint.three_d_yards, 0.);
        assert_eq!(remaining.pose_to_waypoint_unvalidated.three_d_yards, 3.);
        assert_eq!(controller.route_snapshot(), snapshot);
        assert!(
            controller
                .remaining_route_estimate(current, points[2])
                .is_none(),
            "near but different requested endpoint is not same measure"
        );
        assert!(
            controller
                .remaining_route_estimate(WorldPosition { map: 2, ..current }, goal)
                .is_none()
        );
        assert!(
            controller
                .remaining_route_estimate(
                    WorldPosition {
                        point: Vec3::new(100., 0., 0.),
                        ..current
                    },
                    goal
                )
                .is_none()
        );
        std::fs::remove_dir(maps_dir).unwrap();
    }

    #[test]
    fn installed_route_evidence_is_bounded_and_revisions_survive_clear() {
        let maps_dir = std::env::temp_dir().join(format!(
            "wow-controller-route-evidence-{}",
            std::process::id()
        ));
        std::fs::create_dir(&maps_dir).unwrap();
        let controller = MovementController::new(TerrainSampler::new(&maps_dir).unwrap());
        let origin = Vec3::new(0.0, 0.0, 0.0);
        let destination = Vec3::new(139.0, 0.0, 0.0);
        let points = (0..140)
            .map(|offset| Vec3::new(offset as f32, 0.0, 0.0))
            .collect();
        let plan = planned_route(1, destination, points, vec![None; 140]).unwrap();
        controller.install_route(plan.clone(), origin);

        let mut player = WorldPosition {
            map: 1,
            point: origin,
            orientation: 0.,
        };
        assert!(controller.route_is_ready(player, destination));
        player.point = Vec3::new(365., -311., 33.);
        assert!(!controller.route_is_ready(player, destination));

        let snapshot = controller.route_snapshot().unwrap();
        assert_eq!(snapshot["revision"], 1);
        assert_eq!(snapshot["point_count"], 140);
        assert_eq!(snapshot["waypoints"].as_array().unwrap().len(), 128);
        assert_eq!(snapshot["truncated"], true);

        *lock_recover(&controller.geometry) = Some(GeometryEvidence {
            recorded_at: Instant::now() - Duration::from_secs(1),
            map: 1,
            probes: Some(vec![[0.0; 3]; 3]),
            sample: None,
            assessment: None,
            static_clearance: None,
            static_blocker: None,
            shortened_for_static_obstruction: false,
            ground_contact_failure: None,
        });
        let geometry = controller.geometry_snapshot().unwrap();
        assert!(geometry["record_age_ms"].as_u64().unwrap() >= 1000);
        assert!(geometry["samples"].is_null());
        assert_eq!(geometry["assessment"], "unavailable");
        controller.clear_route();
        assert!(controller.geometry_snapshot().is_none());
        assert!(controller.route_snapshot().is_none());
        controller.install_route(plan, origin);
        assert_eq!(controller.route_snapshot().unwrap()["revision"], 2);
        std::fs::remove_dir(maps_dir).unwrap();
    }

    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn recorded_distance_moves_10_and_4_compare_raw_and_routine_routes() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap();
        // Persistent TEST2 run1798153364504-61569, seq301/304 move10
        // and seq46–49 move4. Reproduce same start/goal and .7 straightness.
        // Both had 7 yd/s nominal run speed; arrival range and 3D mode
        // are not in their captured records. The far-goal four-step prefix
        // uses a 5-yard 3D fixture envelope only, not an asserted historical value.
        for (name, origin, goal) in [
            (
                "move10",
                WorldPosition {
                    map: 0,
                    point: Vec3::new(-8949.64, -185.389_62, 79.536_19),
                    orientation: -1.524_923_4,
                },
                Vec3::new(-8903.282, -160.729_55, 82.181_77),
            ),
            (
                "move4",
                WorldPosition {
                    map: 0,
                    point: Vec3::new(-8908.877, -133.393_98, 80.496_38),
                    orientation: 4.143_132_7,
                },
                Vec3::new(-8947.64, -132.319, 83.7199),
            ),
        ] {
            let inspect = |label: &str, result: &Result<PlannedRoute, NavigationError>| match result
            {
                Ok(plan) => eprintln!(
                    "{name} {label}: endpoints_and_lengths={:?} points={} integrity={:?} physical_prefix={:?}",
                    plan.measurements(origin),
                    plan.points().len(),
                    plan.integrity_issue(),
                    controller.preview_ground_route_prefix(plan, origin, 0.7, 5., true, &|| false)
                ),
                Err(error) => eprintln!("{name} {label}: failure={error:?}"),
            };
            let direct = controller.plan_route_cancellable(origin, goal, &|| false);
            inspect("direct target", &direct);
            let waypoints = routine_route_waypoints(origin.point, goal, 0.7).unwrap();
            let side = ((origin.point.x.to_bits() ^ goal.y.to_bits()) & 1) as usize;
            for i in [side, 1 - side] {
                let plan = controller.plan_route_via_until(origin, waypoints[i], goal, &|| false);
                eprintln!("{name} routine via {i} waypoint {:?}", waypoints[i]);
                inspect("routine via", &plan);
            }
            let actual =
                controller.plan_route_cancellable_with_straightness(origin, goal, 0.7, &|| false);
            inspect("existing policy selected", &actual);
            assert!(
                actual.is_ok(),
                "captured episode had an installed plan; actual asset replay differs: {actual:?}"
            );
        }
    }

    // Test-only instrumentation: measure the same checked executor from an
    // isolated cursor. Never infer that the raw route polyline is walkable.
    struct MeasuredPrefix {
        steps: usize,
        arc: f32,
        elapsed: Duration,
        outcome: &'static str,
        blocker: Option<String>,
        segment: Option<(WorldPosition, Vec3)>,
    }

    fn measure_isolated_prefix(
        controller: &MovementController,
        cursor: &RouteCursor,
        origin: WorldPosition,
        goal: Vec3,
        horizon: f32,
        step_limit: usize,
        budget: Duration,
    ) -> MeasuredPrefix {
        let probe = controller.isolated_probe(0.7);
        *lock_recover(&probe.route) = Some(cursor.clone());
        let started = Instant::now();
        let mut pose = origin;
        let mut measured = MeasuredPrefix {
            steps: 0,
            arc: 0.,
            elapsed: Duration::ZERO,
            outcome: "step_cap",
            blocker: None,
            segment: None,
        };
        for _ in 0..step_limit {
            if started.elapsed() >= budget {
                measured.outcome = "budget_partial";
                break;
            }
            let result =
                probe.next_step_with_3d_arrival(pose, goal, 5., LocomotionMode::Ground, true);
            if started.elapsed() >= budget {
                measured.outcome = "budget_partial";
                break;
            }
            match result {
                Ok(Some(step)) => {
                    measured.steps += 1;
                    measured.arc += pose.point.distance(step.next);
                    pose.point = step.next;
                    if measured.arc >= horizon {
                        measured.outcome = "horizon";
                        break;
                    }
                }
                Ok(None) => {
                    measured.outcome = "arrival";
                    break;
                }
                Err(NavigationError::LocalGeometryBlocked)
                    if probe.local_geometry_failure(pose)
                        == Some(LocalGeometryFailureKind::StaticObstruction) =>
                {
                    measured.outcome = "confirmed_static_blocker";
                    if let Some(evidence) = probe.geometry_snapshot() {
                        measured.blocker = evidence
                            .get("static_blocker")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned);
                    }
                    measured.segment = lock_recover(&probe.geometry)
                        .as_ref()
                        .and_then(|evidence| evidence.probes.as_ref()?.last().copied())
                        .map(|[x, y, z]| (pose, Vec3::new(x, y, z)));
                    break;
                }
                Err(error) => {
                    eprintln!("measured prefix other error: {error:?}");
                    measured.outcome = "unknown_or_other_error";
                    break;
                }
            }
        }
        measured.elapsed = started.elapsed();
        measured
    }

    fn log_measured_prefix(label: &str, result: &MeasuredPrefix) {
        eprintln!(
            "{label}: steps={} checked_arc={:.3}yd time_us={} outcome={} blocker={:?} segment={:?}",
            result.steps,
            result.arc,
            result.elapsed.as_micros(),
            result.outcome,
            result.blocker,
            result.segment
        );
    }

    #[test]
    #[ignore = "requires WOW_TEST_DATA terrain, MMAP and VMAP"]
    fn recorded_ice_cave_mouth() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let nav = lookahead_asset_controller(&root);
        let goal = Vec3::new(-6508.82, 300.758, 370.446);
        for point in [
            Vec3::new(-6487.8584, 485.7239, 387.69492),
            Vec3::new(-6487.8486, 485.73685, 387.69553),
            Vec3::new(-6487.8174, 485.5364, 387.69287),
            Vec3::new(-6487.9009, 485.70422, 387.69275),
        ] {
            let origin = WorldPosition {
                map: 0,
                point,
                orientation: -2.8999238,
            };
            let base = nav.plan_route_cancellable(origin, goal, &|| false).unwrap();
            for maximum in [0.7, 1., 1.05] {
                let probe = nav.isolated_probe(maximum);
                probe.install_route(base.clone(), point);
                let mut pose = origin;
                for _ in 0..50 {
                    let step =
                        probe.next_step_with_3d_arrival(pose, goal, 18., LocomotionMode::Ground, true);
                    let step = step
                        .unwrap_or_else(|e| {
                            panic!("{point:?} budget {maximum} blocked at {pose:?}: {e:?}")
                        })
                        .expect("early arrival");
                    assert!(
                        probe.local_geometry_failure(pose).is_none(),
                        "{point:?} budget {maximum} {pose:?} to {:?}",
                        step.next
                    );
                    assert!(pose.point.distance(step.next) <= maximum + 0.001);
                    pose.point = step.next;
                    if pose.point.x < -6502. {
                        break;
                    }
                }
                assert!(pose.point.x < -6502., "failed to cross the cave mouth");
            }
        }
    }

    fn lookahead_asset_controller(root: &std::path::Path) -> MovementController {
        MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap()
        .with_maximum_step(0.7)
    }

    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn checked_ten_yard_lookahead_detects_same_route_blocker_before_close_contact() {
        use std::collections::VecDeque;
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = lookahead_asset_controller(&root);
        // Fresh raw routes from captured endpoints, not historical cursors or
        // a splice across revisions. Each candidate is installed only once;
        // the earlier pose and blocker must belong to that exact route.
        let candidates = [
            (
                "move10 endpoints",
                Vec3::new(-8_949.64, -185.38962, 79.53619),
                Vec3::new(-8_903.282, -160.72955, 82.18177),
            ),
            (
                "move23 endpoints",
                Vec3::new(-8_951.959, -136.40303, 83.41922),
                Vec3::new(-8_902.59, -162.606, 82.0223),
            ),
            (
                "fence earlier endpoints",
                Vec3::new(-8_933.252, -163.21306, 80.9673),
                Vec3::new(-8_850.29, -224.03, 81.7778),
            ),
        ];
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut witness = None;
        for (name, from, goal) in candidates {
            let mut pose = WorldPosition {
                map: 0,
                point: from,
                orientation: 0.,
            };
            let Ok(plan) =
                controller.plan_route_cancellable(pose, goal, &|| Instant::now() >= deadline)
            else {
                eprintln!("{name}: raw route unavailable");
                continue;
            };
            controller.install_route(plan, pose.point);
            let revision = controller.installed_route_revision().unwrap();
            let mut history = VecDeque::new();
            let mut arc = 0.;
            for _ in 0..180 {
                if Instant::now() >= deadline {
                    break;
                }
                let cursor = lock_recover(&controller.route).as_ref().unwrap().clone();
                if history.len() >= 32 {
                    history.pop_front();
                }
                history.push_back((pose, cursor, arc));
                match controller.next_step_with_3d_arrival(
                    pose,
                    goal,
                    5.,
                    LocomotionMode::Ground,
                    true,
                ) {
                    Ok(Some(step)) => {
                        arc += pose.point.distance(step.next);
                        pose.point = step.next;
                    }
                    Err(NavigationError::LocalGeometryBlocked)
                        if controller.local_geometry_failure(pose)
                            == Some(LocalGeometryFailureKind::StaticObstruction) =>
                    {
                        let actual = controller.geometry_snapshot().unwrap();
                        let model = actual["static_blocker"].as_str().unwrap().to_owned();
                        let actual_endpoint = lock_recover(&controller.geometry)
                            .as_ref()
                            .unwrap()
                            .probes
                            .as_ref()
                            .unwrap()
                            .last()
                            .copied()
                            .unwrap();
                        let actual_segment = (
                            pose,
                            Vec3::new(actual_endpoint[0], actual_endpoint[1], actual_endpoint[2]),
                        );
                        if let Some((earlier, cursor, earlier_arc)) = history
                            .into_iter()
                            .rev()
                            .find(|(_, _, at)| (5.0..=8.0).contains(&(arc - *at)))
                        {
                            assert_eq!(cursor.revision, revision);
                            eprintln!(
                                "{name}: constructed same-revision replay {revision}, positive {model} at checked_arc {:.3}yd after earlier pose {:?}; segment {actual_segment:?}",
                                arc - earlier_arc,
                                earlier
                            );
                            witness = Some((earlier, cursor, goal, model, actual_segment));
                        } else {
                            eprintln!(
                                "{name}: blocker at arc {arc}, no earlier 5–8yd checked cursor"
                            );
                        }
                        break;
                    }
                    other => {
                        eprintln!("{name}: stopped at arc {arc}: {other:?}");
                        break;
                    }
                }
            }
            if witness.is_some() {
                break;
            }
        }
        let (earlier,cursor,goal,model,actual_segment) = witness.expect("bounded same-route fixture must provide positive blocker; no cross-revision assumption");
        *lock_recover(&controller.route) = Some(cursor.clone());
        let original = controller.route_snapshot();
        let stable_geometry = || {
            controller.geometry_snapshot().map(|mut snapshot| {
                snapshot.as_object_mut().unwrap().remove("record_age_ms");
                snapshot
            })
        };
        let original_geometry = stable_geometry();
        let baseline = measure_isolated_prefix(
            &controller,
            &cursor,
            earlier,
            goal,
            3.,
            2,
            Duration::from_millis(35),
        );
        log_measured_prefix("historical rolling warm 2", &baseline);
        let baseline_plan = measure_isolated_prefix(
            &controller,
            &cursor,
            earlier,
            goal,
            3.,
            4,
            Duration::from_millis(35),
        );
        log_measured_prefix("historical prefix warm 4", &baseline_plan);
        assert!(baseline.blocker.is_none() && baseline_plan.blocker.is_none());
        let cold = lookahead_asset_controller(&root);
        let cold_result = measure_isolated_prefix(
            &cold,
            &cursor,
            earlier,
            goal,
            10.,
            24,
            Duration::from_millis(35),
        );
        log_measured_prefix("proposed ten-yard cold at original budget", &cold_result);
        let mut elapsed = Vec::new();
        for index in 0..8 {
            let trial = measure_isolated_prefix(
                &controller,
                &cursor,
                earlier,
                goal,
                10.,
                24,
                Duration::from_millis(35),
            );
            if trial.outcome == "confirmed_static_blocker" {
                assert_eq!(trial.blocker.as_deref(), Some(model.as_str()));
                assert_eq!(trial.segment, Some(actual_segment));
            }
            log_measured_prefix(
                &format!("proposed ten-yard warm sample {index} at original budget"),
                &trial,
            );
            elapsed.push(trial.elapsed.as_micros());
        }
        elapsed.sort_unstable();
        eprintln!(
            "warm 8 samples time_us p50={} p95={} max={}",
            elapsed[3], elapsed[7], elapsed[7]
        );
        let proof = measure_isolated_prefix(
            &controller,
            &cursor,
            earlier,
            goal,
            10.,
            24,
            Duration::from_millis(250),
        );
        log_measured_prefix("ten-yard diagnostic only, 250ms cap", &proof);
        assert_eq!(proof.blocker.as_deref(), Some(model.as_str()));
        assert_eq!(proof.segment, Some(actual_segment));
        assert!((5.0..=10.0).contains(&proof.arc));
        let cancelled = controller.isolated_probe(0.7);
        *lock_recover(&cancelled.route) = Some(cursor.clone());
        assert_eq!(
            cancelled
                .preview_installed_prefix(
                    earlier,
                    goal,
                    5.,
                    true,
                    GroundPreviewOptions::default(),
                    &|| true
                )
                .unwrap_err()
                .error,
            NavigationError::RoutePlanningCancelled
        );
        let actual = controller.preview_current_ground_prefix(earlier, goal, 0.7, 5., true);
        assert_eq!(controller.route_snapshot(), original);
        assert_eq!(stable_geometry(), original_geometry);
        let actual = actual.expect_err(
            "rolling API must report the exact positive obstruction before close contact",
        );
        assert!(actual.static_obstruction);
        assert_eq!(actual.segment, Some(actual_segment));
        let measurement = actual.measurement.unwrap();
        assert_eq!(measurement.completion, GroundPreviewCompletion::Error);
        assert_eq!(measurement.checked_steps, proof.steps);
        assert!((measurement.checked_arc_yards - proof.arc).abs() < 0.001);
        eprintln!("production rolling measured {measurement:?}");
    }

    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn checked_ten_yard_lookahead_open_route_and_unknown_control() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = lookahead_asset_controller(&root);
        let pose = WorldPosition {
            map: 0,
            point: Vec3::new(-8908.877, -133.39398, 80.49638),
            orientation: 4.1431327,
        };
        let goal = Vec3::new(-8947.64, -132.319, 83.7199);
        assert!(matches!(
            controller.preview_current_ground_prefix(pose, goal, 0.7, 5., true),
            Err(GroundRoutePreviewFailure {
                error: NavigationError::RouteCursorMissing,
                static_obstruction: false,
                ..
            })
        ));
        let plan = controller
            .plan_route_cancellable(pose, goal, &|| false)
            .unwrap();
        controller.install_route(plan, pose.point);
        let cursor = lock_recover(&controller.route).as_ref().unwrap().clone();
        let original = controller.route_snapshot();
        let original_geometry = controller.geometry_snapshot();
        let probe = controller.isolated_probe(0.7);
        *lock_recover(&probe.route) = Some(cursor.clone());
        let partial_report = probe
            .preview_installed_prefix(
                pose,
                goal,
                5.,
                true,
                GroundPreviewOptions {
                    budget: Some(Duration::ZERO),
                    measure_room: false,
                    ..Default::default()
                },
                &|| false,
            )
            .unwrap();
        assert_eq!(
            partial_report.completion,
            GroundPreviewCompletion::BudgetPartial
        );
        assert_eq!(partial_report.checked_steps, 0);
        assert_eq!(partial_report.checked_arc_yards, 0.);
        let partial =
            measure_isolated_prefix(&controller, &cursor, pose, goal, 10., 24, Duration::ZERO);
        assert_eq!(partial.outcome, "budget_partial");
        assert!(partial.blocker.is_none());
        let proof = measure_isolated_prefix(
            &controller,
            &cursor,
            pose,
            goal,
            10.,
            24,
            Duration::from_millis(250),
        );
        log_measured_prefix("open route ten-yard diagnostic", &proof);
        assert_eq!(proof.outcome, "horizon");
        assert!(proof.arc >= 10. && proof.blocker.is_none());
        assert_eq!(
            controller
                .preview_current_ground_prefix(pose, goal, 0.7, 5., true)
                .unwrap()
                .completion,
            GroundPreviewCompletion::Horizon
        );
        assert_eq!(controller.route_snapshot(), original);
        assert_eq!(controller.geometry_snapshot(), original_geometry);
    }

    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn route_room_real_asset_sensor_open_and_wall_adjacent_checked_center() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = lookahead_asset_controller(&root);
        let deadline = Instant::now() + Duration::from_secs(20);
        let cancelled = || Instant::now() >= deadline;
        let mut open = false;
        let mut wall_adjacent = false;
        for (name, from, goal) in [
            (
                "open route",
                Vec3::new(-8908.877, -133.39398, 80.49638),
                Vec3::new(-8947.64, -132.319, 83.7199),
            ),
            (
                "move10 constructed raw route",
                Vec3::new(-8_949.64, -185.38962, 79.53619),
                Vec3::new(-8_903.282, -160.72955, 82.18177),
            ),
        ] {
            let mut pose = WorldPosition {
                map: 0,
                point: from,
                orientation: 0.,
            };
            let plan = controller
                .plan_route_cancellable(pose, goal, &cancelled)
                .unwrap();
            let preview = controller
                .preview_ground_route_prefix_with_room(&plan, pose, 0.7, 5., true, &cancelled);
            eprintln!("{name}: same checked prefix with matched room samples {preview:?}");
            controller.install_route(plan, pose.point);
            for _ in 0..40 {
                if cancelled() {
                    break;
                }
                let Ok(Some(step)) = controller.next_step_with_3d_arrival(
                    pose,
                    goal,
                    5.,
                    LocomotionMode::Ground,
                    true,
                ) else {
                    break;
                };
                let center_clear = lock_recover(&controller.geometry)
                    .as_ref()
                    .is_some_and(|e| e.static_clearance == Some(StaticClearance::Clear));
                if center_clear {
                    let cursor_before = controller.route_snapshot();
                    let left = controller.measured_room_side(
                        pose,
                        Vec3::new(
                            step.next.x - pose.point.x,
                            step.next.y - pose.point.y,
                            step.next.z - pose.point.z,
                        ),
                        1.,
                        &cancelled,
                    );
                    let right = controller.measured_room_side(
                        pose,
                        Vec3::new(
                            step.next.x - pose.point.x,
                            step.next.y - pose.point.y,
                            step.next.z - pose.point.z,
                        ),
                        -1.,
                        &cancelled,
                    );
                    assert_eq!(controller.route_snapshot(), cursor_before);
                    if name == "open route" && left == Some(true) && right == Some(true) {
                        open = true;
                        eprintln!(
                            "{name} checked center {:?}->{:?}; positive lateral support and static clear both sides",
                            pose.point, step.next
                        );
                        break;
                    }
                    if name != "open route"
                        && matches!(
                            (left, right),
                            (Some(true), Some(false)) | (Some(false), Some(true))
                        )
                    {
                        wall_adjacent = true;
                        eprintln!(
                            "{name} checked center {:?}->{:?}; positive left/right probes {left:?}/{right:?}",
                            pose.point, step.next
                        );
                        break;
                    }
                }
                pose.point = step.next;
            }
        }
        assert!(
            open,
            "actual asset open control needs positive bilateral clearance"
        );
        assert!(
            wall_adjacent,
            "actual asset wall-adjacent control needs forward clear and positive side obstruction, not inferred narrowness"
        );
    }

    // Test-only, independent actual checked-cursor experiment. Positive
    // endpoints are retained only after the existing exact static/ground
    // validator succeeds; no route points or nominal via count as movement.
    #[derive(Debug)]
    struct JoinedReplayPrefix {
        poses: Vec<WorldPosition>,
        outcome: &'static str,
        error: Option<NavigationError>,
        failure: Option<LocalGeometryFailureKind>,
        geometry: Option<serde_json::Value>,
    }

    fn joined_replay_advance_pose(pose: &mut WorldPosition, next: Vec3) {
        let dx = next.x - pose.point.x;
        let dy = next.y - pose.point.y;
        if dx.hypot(dy) > 0.01 {
            pose.orientation = dy.atan2(dx);
        }
        pose.point = next;
    }

    fn joined_replay_at_goal(pose: WorldPosition, destination: Vec3, arrival: (f32, bool)) -> bool {
        let distance = if arrival.1 {
            pose.point.distance(destination)
        } else {
            (pose.point.x - destination.x).hypot(pose.point.y - destination.y)
        };
        distance <= arrival.0
    }

    fn joined_replay_prefix(
        controller: &MovementController,
        request: GroundPreviewRequest,
        destination: Vec3,
        step_limit: usize,
        horizon: Option<f32>,
        deadline: Instant,
    ) -> JoinedReplayPrefix {
        let arrival = (request.acceptable_range, request.use_3d_arrival);
        let probe = controller.isolated_probe(request.maximum_step);
        *lock_recover(&probe.route) = lock_recover(&controller.route).clone();
        let mut pose = request.current;
        let mut result = JoinedReplayPrefix {
            poses: vec![pose],
            outcome: "step_limit",
            error: None,
            failure: None,
            geometry: None,
        };
        let mut arc = 0.;
        for _ in 0..step_limit {
            if Instant::now() >= deadline {
                result.outcome = "budget_partial";
                break;
            }
            let step = probe.next_step_with_3d_arrival(
                pose,
                destination,
                arrival.0,
                LocomotionMode::Ground,
                arrival.1,
            );
            if Instant::now() >= deadline {
                result.outcome = "budget_partial";
                break;
            }
            match step {
                Ok(Some(step)) if probe.positively_checked_ground_step(pose, step.next) => {
                    arc += pose.point.distance(step.next);
                    joined_replay_advance_pose(&mut pose, step.next);
                    result.poses.push(pose);
                    if horizon.is_some_and(|horizon| arc >= horizon) {
                        result.outcome = "horizon";
                        break;
                    }
                }
                Ok(Some(_)) => {
                    result.outcome = "not_positive";
                    result.geometry = probe.geometry_snapshot();
                    break;
                }
                Ok(None) => {
                    result.outcome = if joined_replay_at_goal(pose, destination, arrival) {
                        "arrival"
                    } else {
                        "not_original_goal_arrival"
                    };
                    break;
                }
                Err(error) => {
                    result.outcome = "checked_failure";
                    result.error = Some(error);
                    result.failure = probe.local_geometry_failure(pose);
                    result.geometry = probe.geometry_snapshot();
                    break;
                }
            }
        }
        result
    }

    fn joined_replay_positive_prefix(result: &JoinedReplayPrefix, required: usize) -> bool {
        result.outcome == "arrival"
            || (result.outcome == "step_limit" && result.poses.len().saturating_sub(1) >= required)
    }

    fn joined_replay_local_failure(result: &JoinedReplayPrefix) -> bool {
        result.outcome == "checked_failure"
            && (matches!(
                result.failure,
                Some(
                    LocalGeometryFailureKind::StaticObstruction
                        | LocalGeometryFailureKind::GroundSupport
                        | LocalGeometryFailureKind::UnsafeGrade
                )
            ) || result
                .geometry
                .as_ref()
                .is_some_and(|e| e["assessment"] == "floor_discontinuity"))
    }

    struct JoinedReplayCandidate {
        plan: PlannedRoute,
        via: Vec3,
        positive_steps: usize,
        actual_checked_end: WorldPosition,
    }

    fn joined_replay_candidate(
        controller: &MovementController,
        current: WorldPosition,
        destination: Vec3,
        arrival: (f32, bool),
        maximum_step: f32,
        preview: &JoinedReplayPrefix,
        limits: (Instant, Duration),
    ) -> Option<JoinedReplayCandidate> {
        // Anchor selects a waypoint only. Every candidate begins at current,
        // not at the future pose, and keeps exactly the original destination.
        let ahead = preview.poses.len().saturating_sub(1).saturating_sub(3);
        let anchor = preview.poses[ahead];
        let required = ahead + 18;
        let started = Instant::now();
        // One shared deadline for the entire candidate batch, intersected
        // with the case fence. Each real planner receives this same cancel.
        let deadline = limits
            .0
            .min(started + limits.1.min(ROUTE_PLANNING_DEADLINE));
        let cancel = || Instant::now() >= deadline;
        let original_route = controller.route_snapshot();
        let mut selected = None;
        let mut probes = 0;
        for index in 0..16 {
            if cancel() {
                break;
            }
            let angle = index as f32 * std::f32::consts::TAU / 16.;
            let requested = Vec3::new(
                anchor.point.x + 3. * angle.cos(),
                anchor.point.y + 3. * angle.sin(),
                anchor.point.z,
            );
            let projected = match controller.project_grounded_waypoint_until(
                WorldPosition {
                    point: requested,
                    ..anchor
                },
                &cancel,
            ) {
                Ok(projected) => projected,
                Err(error) => {
                    eprintln!(
                        "ring index={index} requested={requested:?} projection_error={error:?} elapsed_ms={}",
                        started.elapsed().as_millis()
                    );
                    continue;
                }
            };
            let via = projected.point;
            if (via.x - requested.x).hypot(via.y - requested.y) > 0.25
                || (via.z - anchor.point.z).abs() > crate::vmap::FLOOR_MATCH_YARDS
            {
                eprintln!(
                    "ring index={index} requested={requested:?} projected={via:?} projection_out_of_scope elapsed_ms={}",
                    started.elapsed().as_millis()
                );
                continue;
            }
            probes += 1;
            let plan = match controller.plan_ground_route_via(current, via, destination, &cancel) {
                Ok(plan) => plan,
                Err(error) => {
                    eprintln!(
                        "ring index={index} requested={requested:?} projected={via:?} plan_error={error:?} elapsed_ms={}",
                        started.elapsed().as_millis()
                    );
                    continue;
                }
            };
            if cancel() || plan.destination != destination || plan.integrity_issue().is_some() {
                eprintln!(
                    "ring index={index} requested={requested:?} projected={via:?} plan_rejected destination={:?} integrity={:?} cancelled={} elapsed_ms={}",
                    plan.destination,
                    plan.integrity_issue(),
                    cancel(),
                    started.elapsed().as_millis()
                );
                continue;
            }
            let probe = controller.isolated_probe(maximum_step);
            probe.install_route(plan.clone(), current.point);
            let proof = joined_replay_prefix(
                &probe,
                GroundPreviewRequest {
                    current,
                    maximum_step,
                    acceptable_range: arrival.0,
                    use_3d_arrival: arrival.1,
                },
                destination,
                required,
                None,
                deadline,
            );
            let accepted = !cancel() && joined_replay_positive_prefix(&proof, required);
            let positive_steps = proof.poses.len() - 1;
            let actual_checked_end = *proof.poses.last().unwrap();
            eprintln!(
                "ring index={index} requested={requested:?} projected={via:?} planned=true required={required} positive_steps={positive_steps} actual_checked_end={actual_checked_end:?} proof_outcome={} error={:?} failure={:?} blocker={:?} accepted={accepted} elapsed_ms={}",
                proof.outcome,
                proof.error,
                proof.failure,
                proof
                    .geometry
                    .as_ref()
                    .and_then(|e| e.get("static_blocker")),
                started.elapsed().as_millis()
            );
            if accepted {
                selected = Some(JoinedReplayCandidate {
                    plan,
                    via,
                    positive_steps,
                    actual_checked_end,
                });
                break;
            }
        }
        assert_eq!(
            controller.route_snapshot(),
            original_route,
            "probe may not change actual cursor"
        );
        eprintln!(
            "joined candidate: current={current:?} anchor={anchor:?} ahead={ahead} required={required} probes={probes} elapsed_ms={} budget_expired={} accepted={}",
            started.elapsed().as_millis(),
            cancel(),
            selected.is_some()
        );
        selected
    }

    #[derive(Debug)]
    struct ExtendedReplayResult {
        pose: WorldPosition,
        steps: usize,
        recoveries: usize,
        outcome: &'static str,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum JoinedReplayMode {
        Diagnostic,
        StrictDiagnostic,
        ControllerApi,
        ControllerApiStrongerFirstProof,
    }

    fn extended_replay_walk(
        controller: &MovementController,
        origin: WorldPosition,
        destination: Vec3,
        arrival: (f32, bool),
        maximum_step: f32,
        join_budget: Option<Duration>,
        replay_mode: JoinedReplayMode,
    ) -> ExtendedReplayResult {
        let started = Instant::now();
        let deadline = started + Duration::from_secs(45);
        let probe = controller.isolated_probe(maximum_step);
        let mut result = ExtendedReplayResult {
            pose: origin,
            steps: 0,
            recoveries: 0,
            outcome: "step_cap",
        };
        let Ok(plan) =
            probe.plan_route_cancellable(origin, destination, &|| Instant::now() >= deadline)
        else {
            result.outcome = "initial_plan_unavailable";
            return result;
        };
        assert_eq!(plan.destination, destination);
        probe.install_route(plan, origin.point);
        for _ in 0..1500 {
            if Instant::now() >= deadline {
                result.outcome = "case_budget_partial";
                break;
            }
            if matches!(
                replay_mode,
                JoinedReplayMode::ControllerApi | JoinedReplayMode::ControllerApiStrongerFirstProof
            ) {
                let request = GroundStaticJoinRequest {
                    context: GroundPreviewContext {
                        stamp: ValidityStamp::default(),
                        character: 1,
                    },
                    current: result.pose,
                    destination,
                    maximum_step,
                    acceptable_range: arrival.0,
                    use_3d_arrival: arrival.1,
                };
                let (preview, evidence) =
                    probe.preview_current_ground_prefix_for_static_join(request);
                if let Err(failure) = preview {
                    if !failure.static_obstruction {
                        assert!(
                            evidence.is_none(),
                            "nonstatic may not produce join evidence"
                        );
                        result.outcome = "nonstatic_checked_failure";
                        break;
                    }
                    let Some(evidence) = evidence else {
                        result.outcome = "static_witness_unavailable";
                        break;
                    };
                    if result.recoveries >= 24 {
                        result.outcome = "recovery_cap";
                        break;
                    }
                    eprintln!(
                        "actual API static evidence: current={:?}, anchor={:?}, ahead={}, segment={:?}",
                        request.current, evidence.anchor, evidence.ahead, evidence.segment
                    );
                    // The earlier Quest comparison is test-only: require
                    // additional positive onward steps at the first actual
                    // static witness, never at a later floor/unknown failure.
                    // Both the real planner and diagnostic share one absolute
                    // batch fence, intersected with the whole-case fence.
                    let stronger_first = replay_mode
                        == JoinedReplayMode::ControllerApiStrongerFirstProof
                        && result.recoveries == 0;
                    let batch_started = Instant::now();
                    let batch_deadline = deadline.min(batch_started + ROUTE_PLANNING_DEADLINE);
                    let candidate_count = std::cell::Cell::new(0);
                    let candidate = probe.plan_static_obstruction_join(
                        request,
                        &evidence,
                        &|| Instant::now() >= if stronger_first { batch_deadline } else { deadline },
                        |plan, step| {
                            if !stronger_first || step.is_some() {
                                return true;
                            }
                            let ordinal = candidate_count.get() + 1;
                            candidate_count.set(ordinal);
                            let candidate_probe = probe.isolated_probe(maximum_step);
                            candidate_probe.install_route(plan.clone(), request.current.point);
                            let required = 36.max(evidence.ahead + 18);
                            let proof = joined_replay_prefix(
                                &candidate_probe,
                                GroundPreviewRequest {
                                    current: request.current,
                                    maximum_step,
                                    acceptable_range: arrival.0,
                                    use_3d_arrival: arrival.1,
                                },
                                destination,
                                required,
                                None,
                                batch_deadline,
                            );
                            let mut points = vec![request.current.point];
                            let repeated = proof.poses.iter().skip(1).any(|pose| {
                                let repeats = static_join_step_repeats(&points, pose.point);
                                points.push(pose.point);
                                repeats
                            });
                            let accepted = Instant::now() < batch_deadline
                                && !repeated
                                && proof.poses.len() > 1
                                && joined_replay_positive_prefix(&proof, required);
                            // Ordinal denotes an actual successfully planned
                            // candidate; failed ring projections/plans do not
                            // reach the production risk callback.
                            eprintln!(
                                "stronger first static planned_candidate={ordinal} route_points={} required={required} positive_steps={} checked_end={:?} outcome={} error={:?} failure={:?} repeated={repeated} accepted={accepted} elapsed_ms={}",
                                plan.points().len(),
                                proof.poses.len() - 1,
                                proof.poses.last(),
                                proof.outcome,
                                proof.error,
                                proof.failure,
                                batch_started.elapsed().as_millis()
                            );
                            accepted
                        },
                    );
                    if stronger_first {
                        eprintln!(
                            "stronger first static batch planned_candidates={} elapsed_ms={} budget_expired={}",
                            candidate_count.get(),
                            batch_started.elapsed().as_millis(),
                            Instant::now() >= batch_deadline
                        );
                    }
                    let Ok(Some(candidate)) = candidate else {
                        result.outcome = "controller_join_candidate_unavailable";
                        break;
                    };
                    assert_eq!(candidate.plan().destination, destination);
                    assert!(
                        candidate.arrived() || candidate.checked_steps() >= evidence.ahead + 18
                    );
                    eprintln!(
                        "controller join accepted via={:?} actual_checked_end={:?} positive_steps={}",
                        candidate.via(),
                        candidate.checked_end(),
                        candidate.checked_steps()
                    );
                    probe.install_route(candidate.into_plan(), result.pose.point);
                    result.recoveries += 1;
                }
            } else if let Some(join_budget) = join_budget {
                let static_only = replay_mode == JoinedReplayMode::StrictDiagnostic;
                let preview = joined_replay_prefix(
                    &probe,
                    GroundPreviewRequest {
                        current: result.pose,
                        maximum_step,
                        acceptable_range: arrival.0,
                        use_3d_arrival: arrival.1,
                    },
                    destination,
                    GROUND_PREVIEW_MAX_STEPS,
                    Some(GROUND_PREVIEW_HORIZON_YARDS),
                    deadline.min(Instant::now() + GROUND_ROLLING_PREVIEW_BUDGET),
                );
                if static_only && preview.outcome == "checked_failure" {
                    let exact_static = preview.failure
                        == Some(LocalGeometryFailureKind::StaticObstruction)
                        && preview.error == Some(NavigationError::LocalGeometryBlocked);
                    if !exact_static {
                        eprintln!(
                            "strict static-only unresolved: failure={:?} error={:?} geometry={:?}",
                            preview.failure, preview.error, preview.geometry
                        );
                        result.outcome = "nonstatic_checked_failure";
                        break;
                    }
                    // Independently call the actual rolling preview at the
                    // same installed cursor and actual pose. Compare its
                    // positive static segment and count to the stricter
                    // diagnostic trace of contiguous positively checked steps.
                    let actual = probe.preview_current_ground_prefix(
                        result.pose,
                        destination,
                        maximum_step,
                        arrival.0,
                        arrival.1,
                    );
                    let exact_witness = actual.err().is_some_and(|failure| {
                        failure.static_obstruction
                            && failure.error == NavigationError::LocalGeometryBlocked
                            && failure
                                .measurement
                                .is_some_and(|m| m.checked_steps == preview.poses.len() - 1)
                            && failure.segment.is_some_and(|(from, to)| {
                                preview.poses.last().is_some_and(|pose| {
                                    pose.map == from.map && pose.point == from.point
                                }) && preview.geometry.as_ref().is_some_and(|geometry| {
                                    geometry["static_clearance"] == "blocked"
                                        && geometry["static_blocker"].is_string()
                                        && geometry["probes"]
                                            .as_array()
                                            .and_then(|points| points.last())
                                            == Some(&serde_json::json!([to.x, to.y, to.z]))
                                })
                            })
                    });
                    if !exact_witness {
                        eprintln!(
                            "strict static-only actual rolling witness missing or not identical: current={:?} positive={}",
                            result.pose,
                            preview.poses.len() - 1
                        );
                        result.outcome = "static_witness_unavailable";
                        break;
                    }
                    eprintln!(
                        "strict static-only actual rolling witness: current={:?} contiguous_positive={} blocker={:?}",
                        result.pose,
                        preview.poses.len() - 1,
                        preview
                            .geometry
                            .as_ref()
                            .and_then(|g| g.get("static_blocker"))
                    );
                }
                if static_only
                    && preview.outcome == "not_positive"
                    && !preview
                        .geometry
                        .as_ref()
                        .is_some_and(|g| g["static_clearance"] == "separating")
                {
                    eprintln!(
                        "strict static-only nonpositive unresolved: {:?}",
                        preview.geometry
                    );
                    result.outcome = "nonpositive_checked_prefix";
                    break;
                }
                if joined_replay_local_failure(&preview) {
                    eprintln!(
                        "rolling checked failure: current={:?} positive={} failure={:?} error={:?} geometry={:?}",
                        result.pose,
                        preview.poses.len() - 1,
                        preview.failure,
                        preview.error,
                        preview.geometry
                    );
                    if result.recoveries >= 24 {
                        result.outcome = "recovery_cap";
                        break;
                    }
                    let Some(candidate) = joined_replay_candidate(
                        &probe,
                        result.pose,
                        destination,
                        arrival,
                        maximum_step,
                        &preview,
                        (deadline, join_budget),
                    ) else {
                        result.outcome = "joined_candidate_unavailable_or_partial";
                        break;
                    };
                    eprintln!(
                        "joined accepted via={:?} actual_checked_end={:?} positive_steps={}",
                        candidate.via, candidate.actual_checked_end, candidate.positive_steps
                    );
                    probe.install_route(candidate.plan, result.pose.point);
                    result.recoveries += 1;
                }
            }
            match probe.next_step_with_3d_arrival(
                result.pose,
                destination,
                arrival.0,
                LocomotionMode::Ground,
                arrival.1,
            ) {
                Ok(Some(step)) => {
                    joined_replay_advance_pose(&mut result.pose, step.next);
                    result.steps += 1;
                }
                Ok(None) => {
                    result.outcome = if joined_replay_at_goal(result.pose, destination, arrival) {
                        "arrival"
                    } else {
                        "not_original_goal_arrival"
                    };
                    break;
                }
                Err(error) => {
                    eprintln!(
                        "actual checked step failure: pose={:?} step={} error={error:?} failure={:?} geometry={:?}",
                        result.pose,
                        result.steps,
                        probe.local_geometry_failure(result.pose),
                        probe.geometry_snapshot()
                    );
                    result.outcome = "actual_checked_failure";
                    break;
                }
            }
        }
        eprintln!(
            "whole offline walk result={result:?} joined_batch_budget={join_budget:?} maximum_step={maximum_step} elapsed_ms={}",
            started.elapsed().as_millis()
        );
        result
    }

    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn recorded_extended_route_joined_connector_proof_by_step_budget() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = lookahead_asset_controller(&root);
        // Original exact captured graveyard departure validated separately by
        // recorded_graveyard_fence_replays_exact_blocked_corpse_departure.
        // Here fresh current plans, not reconstructed old cursor revisions.
        // Additional endpoints are supplied external replay evidence.
        let corpse = Vec3::new(-6474.6514, 504.4968, 385.9988);
        let original_approach = Vec3::new(-6449.0825, 493.63168, 386.31256);
        let alternate = Vec3::new(-6448.7827, 515.212, 386.41687);
        let quest_center = Vec3::new(2045.1, 1831.24, 107.879);
        let quest_detour = Vec3::new(2045.1, 1841.24, 107.0555);
        let first = WorldPosition {
            map: 0,
            point: Vec3::new(-6163.5254, 348.91656, 399.89258),
            orientation: 2.1324124,
        };
        let second = WorldPosition {
            point: Vec3::new(-6174.386, 349.0508, 400.1921),
            ..first
        };
        let quest = WorldPosition {
            point: Vec3::new(1900.2659, 1687.8843, 87.9507),
            orientation: 0.,
            ..first
        };
        let crate_pose = WorldPosition {
            point: Vec3::new(-6196.383, 383.1063, 391.3065),
            ..first
        };
        eprintln!(
            "immutable corpse={corpse:?}; selected reclaim={alternate:?}; quest center={quest_center:?}, detour={quest_detour:?}, radius=18"
        );
        assert!(quest_center.distance(quest_detour) < 18.);
        eprintln!(
            "original quest center projection: {:?}",
            controller.project_grounded_waypoint(WorldPosition {
                point: quest_center,
                ..quest
            })
        );
        assert_eq!(
            controller.static_asset_roots().unwrap(),
            [
                root.join("maps").as_path(),
                root.join("mmaps").as_path(),
                root.join("vmaps").as_path()
            ]
        );
        let mut failed = Vec::new();
        let mut recoveries = 0usize;
        for maximum_step in [0.7, 1., 1.05] {
            let original = extended_replay_walk(
                &controller,
                first,
                original_approach,
                (3., false),
                maximum_step,
                None,
                JoinedReplayMode::Diagnostic,
            );
            eprintln!("original blocked-approach baseline: {original:?}");
            // Existing short recovery is a one-step local proof, not a proof
            // of onward progress. Compare the actual first step at the
            // externally observed crate site with actual onward checks.
            let heading =
                (alternate.y - crate_pose.point.y).atan2(alternate.x - crate_pose.point.x);
            let old = controller.plan_short_obstruction_recovery(
                crate_pose,
                heading,
                &|| false,
                |_, _| true,
            );
            match old {
                Ok(Some((goal, plan))) => {
                    let short = controller.isolated_probe(0.7);
                    short.install_route(plan, crate_pose.point);
                    if let Ok(Some(step)) =
                        short.next_step(crate_pose, goal, 0.05, LocomotionMode::Ground)
                    {
                        let mut contact = crate_pose;
                        joined_replay_advance_pose(&mut contact, step.next);
                        let onward = controller.isolated_probe(maximum_step);
                        let deadline = Instant::now() + ROUTE_PLANNING_DEADLINE;
                        match onward.plan_route_cancellable(contact, alternate, &|| {
                            Instant::now() >= deadline
                        }) {
                            Ok(plan) => {
                                onward.install_route(plan, contact.point);
                                let proof = joined_replay_prefix(
                                    &onward,
                                    GroundPreviewRequest {
                                        current: contact,
                                        maximum_step,
                                        acceptable_range: 3.,
                                        use_3d_arrival: false,
                                    },
                                    alternate,
                                    18,
                                    None,
                                    deadline,
                                );
                                eprintln!(
                                    "old short actual contact={contact:?} onward_positive={} outcome={} failure={:?} sufficient={}",
                                    proof.poses.len() - 1,
                                    proof.outcome,
                                    proof.failure,
                                    joined_replay_positive_prefix(&proof, 18)
                                );
                            }
                            Err(error) => eprintln!(
                                "old short actual contact={contact:?} onward plan error={error:?}"
                            ),
                        }
                    } else {
                        eprintln!("old short candidate first contact did not reproduce");
                    }
                }
                _ => eprintln!("old short candidate did not reproduce at supplied crate pose"),
            }
            for (label, origin, goal) in [
                ("first graveyard", first, alternate),
                ("second fence", second, alternate),
                ("quest380", quest, quest_detour),
            ] {
                let baseline = extended_replay_walk(
                    &controller,
                    origin,
                    goal,
                    (3., false),
                    maximum_step,
                    None,
                    JoinedReplayMode::Diagnostic,
                );
                let joined = extended_replay_walk(
                    &controller,
                    origin,
                    goal,
                    (3., false),
                    maximum_step,
                    Some(Duration::from_millis(350)),
                    JoinedReplayMode::Diagnostic,
                );
                eprintln!(
                    "{label} max_step={maximum_step} baseline={baseline:?} joined={joined:?}"
                );
                recoveries += joined.recoveries;
                if joined.outcome != "arrival" {
                    failed.push((label, maximum_step, joined.outcome, joined.pose));
                } else if label == "quest380" {
                    assert!(
                        joined.pose.point.distance(quest_center) <= 18.,
                        "detour controller arrival must not replace original search center"
                    );
                }
            }
        }
        assert!(
            failed.is_empty(),
            "actual joined checked replay incomplete: {failed:?}"
        );
        assert!(
            recoveries > 0,
            "no positive joined recovery was required; historical improvement not reproduced"
        );
        // This is offline static/ground execution proof only; no hostile risk,
        // server-authoritative mover, actual reclaim or quest completion claim.
    }

    // Separate diagnostic comparison of the four incomplete 350ms cases.
    // This uses the existing full-route planning deadline, not a change to
    // production short recovery or the rolling movement preview budget.
    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn recorded_extended_route_joined_planner_budget_failed_cases() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = lookahead_asset_controller(&root);
        let first = WorldPosition {
            map: 0,
            point: Vec3::new(-6163.5254, 348.91656, 399.89258),
            orientation: 2.1324124,
        };
        let quest = WorldPosition {
            point: Vec3::new(1900.2659, 1687.8843, 87.9507),
            orientation: 0.,
            ..first
        };
        let alternate = Vec3::new(-6448.7827, 515.212, 386.41687);
        let quest_center = Vec3::new(2045.1, 1831.24, 107.879);
        let quest_detour = Vec3::new(2045.1, 1841.24, 107.0555);
        let mut failed = Vec::new();
        for (label, origin, goal, maximum_step) in [
            ("first graveyard", first, alternate, 0.7),
            ("first graveyard", first, alternate, 1.),
            ("first graveyard", first, alternate, 1.05),
            ("quest380", quest, quest_detour, 0.7),
        ] {
            let measured = extended_replay_walk(
                &controller,
                origin,
                goal,
                (3., false),
                maximum_step,
                Some(ROUTE_PLANNING_DEADLINE),
                JoinedReplayMode::Diagnostic,
            );
            eprintln!("12s shared diagnostic {label} max_step={maximum_step} result={measured:?}");
            if measured.outcome != "arrival"
                || (label == "quest380" && measured.pose.point.distance(quest_center) > 18.)
            {
                failed.push((label, maximum_step, measured.outcome, measured.pose));
            }
        }
        assert!(
            failed.is_empty(),
            "existing full-route planner budget still incomplete: {failed:?}"
        );
    }

    // Distinct metric-only comparison with the supplied external Quest380
    // replay. Controller arrival is not quest completion, nor a replacement
    // of the mission's immutable original search center/radius.
    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn recorded_extended_route_quest380_metric_matched_point_seven() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = lookahead_asset_controller(&root);
        let origin = WorldPosition {
            map: 0,
            point: Vec3::new(1900.2659, 1687.8843, 87.9507),
            orientation: 0.,
        };
        let center = Vec3::new(2045.1, 1831.24, 107.879);
        let detour = Vec3::new(2045.1, 1841.24, 107.0555);
        let measured = extended_replay_walk(
            &controller,
            origin,
            detour,
            (2., true),
            0.7,
            Some(ROUTE_PLANNING_DEADLINE),
            JoinedReplayMode::Diagnostic,
        );
        eprintln!(
            "metric-matched Quest380 .70 2yd 3D diagnostic: result={measured:?} distance_to_detour={} distance_to_center={}",
            measured.pose.point.distance(detour),
            measured.pose.point.distance(center)
        );
        assert_eq!(
            measured.outcome, "arrival",
            "exact metric comparison did not establish valid full walk"
        );
        assert!(joined_replay_at_goal(measured.pose, detour, (2., true)));
        assert!(measured.pose.point.distance(center) <= 18.);
    }

    // Compare a stronger test-only first static candidate proof at the
    // previously blocked mine. The original diagnostic remains unchanged.
    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn recorded_extended_route_quest380_earlier_static_stronger_proof() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = lookahead_asset_controller(&root);
        let origin = WorldPosition {
            map: 0,
            point: Vec3::new(1900.2659, 1687.8843, 87.9507),
            orientation: 0.,
        };
        let center = Vec3::new(2045.1, 1831.24, 107.879);
        let detour = Vec3::new(2045.1, 1841.24, 107.0555);
        let measured = extended_replay_walk(
            &controller,
            origin,
            detour,
            (2., true),
            0.7,
            Some(ROUTE_PLANNING_DEADLINE),
            JoinedReplayMode::ControllerApiStrongerFirstProof,
        );
        eprintln!(
            "Quest380 .70 earlier static stronger proof diagnostic: result={measured:?} distance_to_detour={} distance_to_center={}",
            measured.pose.point.distance(detour),
            measured.pose.point.distance(center)
        );
        assert_eq!(
            measured.outcome, "arrival",
            "earlier positive static comparison did not establish valid full walk"
        );
        assert!(joined_replay_at_goal(measured.pose, detour, (2., true)));
        assert!(measured.pose.point.distance(center) <= 18.);
    }

    // Strict static-only diagnostic, prior to a production joined-controller
    // API. No support/grade/floor/unknown failure can admit a candidate.
    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn recorded_extended_route_static_only_corpse_six_cases() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = lookahead_asset_controller(&root);
        let first = WorldPosition {
            map: 0,
            point: Vec3::new(-6163.5254, 348.91656, 399.89258),
            orientation: 2.1324124,
        };
        let second = WorldPosition {
            point: Vec3::new(-6174.386, 349.0508, 400.1921),
            ..first
        };
        let alternate = Vec3::new(-6448.7827, 515.212, 386.41687);
        let mut failed = Vec::new();
        for maximum_step in [0.7, 1., 1.05] {
            for (label, origin) in [("first graveyard", first), ("second fence", second)] {
                let measured = extended_replay_walk(
                    &controller,
                    origin,
                    alternate,
                    (3., false),
                    maximum_step,
                    Some(ROUTE_PLANNING_DEADLINE),
                    JoinedReplayMode::StrictDiagnostic,
                );
                eprintln!("strict static-only {label} max_step={maximum_step} result={measured:?}");
                if measured.outcome != "arrival" || measured.recoveries == 0 {
                    failed.push((label, maximum_step, measured.outcome, measured.pose));
                }
            }
        }
        assert!(
            failed.is_empty(),
            "strict static-only replay not established: {failed:?}"
        );
    }

    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn recorded_extended_route_controller_static_join_six_cases() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = lookahead_asset_controller(&root);
        let first = WorldPosition {
            map: 0,
            point: Vec3::new(-6163.5254, 348.91656, 399.89258),
            orientation: 2.1324124,
        };
        let second = WorldPosition {
            point: Vec3::new(-6174.386, 349.0508, 400.1921),
            ..first
        };
        let alternate = Vec3::new(-6448.7827, 515.212, 386.41687);
        let mut failed = Vec::new();
        for maximum_step in [0.7, 1., 1.05] {
            for (label, origin) in [("first graveyard", first), ("second fence", second)] {
                let measured = extended_replay_walk(
                    &controller,
                    origin,
                    alternate,
                    (3., false),
                    maximum_step,
                    Some(ROUTE_PLANNING_DEADLINE),
                    JoinedReplayMode::ControllerApi,
                );
                eprintln!(
                    "actual controller API {label} max_step={maximum_step} result={measured:?}"
                );
                if measured.outcome != "arrival" || measured.recoveries == 0 {
                    failed.push((label, maximum_step, measured.outcome, measured.pose));
                }
            }
        }
        assert!(
            failed.is_empty(),
            "controller static join not established: {failed:?}"
        );
    }

    // Ordinary production selection, without the stronger diagnostic
    // callback. All movement budgets must retain the original goal metric.
    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn recorded_quest380_static_join_prefers_actual_onward_proof_all_budgets() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = lookahead_asset_controller(&root);
        let origin = WorldPosition {
            map: 0,
            point: Vec3::new(1900.2659, 1687.8843, 87.9507),
            orientation: 0.,
        };
        let center = Vec3::new(2045.1, 1831.24, 107.879);
        let detour = Vec3::new(2045.1, 1841.24, 107.0555);
        let mut failed = Vec::new();
        for maximum_step in [0.7, 1., 1.05] {
            let measured = extended_replay_walk(
                &controller,
                origin,
                detour,
                (2., true),
                maximum_step,
                Some(ROUTE_PLANNING_DEADLINE),
                JoinedReplayMode::ControllerApi,
            );
            let center_distance = measured.pose.point.distance(center);
            eprintln!(
                "Quest380 normal production choice max_step={maximum_step} result={measured:?} center_distance={center_distance}"
            );
            if measured.outcome != "arrival"
                || !joined_replay_at_goal(measured.pose, detour, (2., true))
                || center_distance > 18.
                || measured.recoveries == 0
            {
                failed.push((
                    maximum_step,
                    measured.outcome,
                    measured.pose,
                    center_distance,
                ));
            }
        }
        assert!(
            failed.is_empty(),
            "ordinary candidate selection did not establish checked Quest380 arrival: {failed:?}"
        );
    }

    // Capture the actual first static obstruction on the .70 route rather
    // than reconstructing a cursor at an externally reported coordinate.
    fn quest380_first_static_join_fixture(
        controller: &MovementController,
        deadline: Instant,
    ) -> (
        MovementController,
        GroundStaticJoinRequest,
        GroundStaticJoinEvidence,
    ) {
        let probe = controller.isolated_probe(0.7);
        let mut request = GroundStaticJoinRequest {
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
            current: WorldPosition {
                map: 0,
                point: Vec3::new(1900.2659, 1687.8843, 87.9507),
                orientation: 0.,
            },
            destination: Vec3::new(2045.1, 1841.24, 107.0555),
            maximum_step: 0.7,
            acceptable_range: 2.,
            use_3d_arrival: true,
        };
        let initial = probe
            .plan_route_cancellable(request.current, request.destination, &|| {
                Instant::now() >= deadline
            })
            .unwrap();
        probe.install_route(initial, request.current.point);
        for _ in 0..1500 {
            assert!(Instant::now() < deadline);
            let (preview, evidence) = probe.preview_current_ground_prefix_for_static_join(request);
            if let Err(failure) = preview {
                assert!(failure.static_obstruction);
                let evidence = evidence.expect("current strict positive static witness");
                eprintln!(
                    "Quest380 first actual static witness current={:?} anchor={:?} ahead={} segment={:?}",
                    request.current, evidence.anchor, evidence.ahead, evidence.segment
                );
                return (probe, request, evidence);
            }
            let step = probe
                .next_step_with_3d_arrival(
                    request.current,
                    request.destination,
                    request.acceptable_range,
                    LocomotionMode::Ground,
                    request.use_3d_arrival,
                )
                .unwrap()
                .expect("first static obstruction before arrival");
            joined_replay_advance_pose(&mut request.current, step.next);
        }
        panic!("first static witness not established within replay step cap");
    }

    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn recorded_quest380_static_join_mandatory_fallback_and_optional_risk_controls() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = lookahead_asset_controller(&root);
        let deadline = Instant::now() + Duration::from_secs(45);
        let (probe, request, evidence) = quest380_first_static_join_fixture(&controller, deadline);
        let original = probe.route_snapshot();
        let required = evidence.ahead + 18;
        assert_eq!(required, 30, "captured actual first witness");
        let make_plan = |index: usize| {
            let cancel = || Instant::now() >= deadline;
            let angle = index as f32 * std::f32::consts::TAU / 16.;
            let anchor = evidence.anchor;
            let requested = Vec3::new(
                anchor.point.x + 3. * angle.cos(),
                anchor.point.y + 3. * angle.sin(),
                anchor.point.z,
            );
            let projected = probe
                .project_grounded_waypoint_until(
                    WorldPosition {
                        point: requested,
                        ..anchor
                    },
                    &cancel,
                )
                .unwrap();
            assert!(
                (projected.point.x - requested.x).hypot(projected.point.y - requested.y) <= 0.25
            );
            assert!((projected.point.z - anchor.point.z).abs() <= crate::vmap::FLOOR_MATCH_YARDS);
            probe
                .plan_ground_route_via(
                    request.current,
                    projected.point,
                    request.destination,
                    &cancel,
                )
                .unwrap()
        };
        // Actual ring1 has mandatory30 but then a floor discontinuity. If
        // no other plan is risk-eligible, the mandatory proof remains valid.
        let narrow = make_plan(1);
        let narrow_probe = probe.isolated_probe(request.maximum_step);
        narrow_probe.install_route(narrow.clone(), request.current.point);
        let prefix = joined_replay_prefix(
            &narrow_probe,
            GroundPreviewRequest {
                current: request.current,
                maximum_step: request.maximum_step,
                acceptable_range: request.acceptable_range,
                use_3d_arrival: request.use_3d_arrival,
            },
            request.destination,
            36,
            None,
            deadline,
        );
        assert_eq!(prefix.poses.len() - 1, required);
        assert_eq!(prefix.error, Some(NavigationError::FloorDiscontinuity));
        let only_narrow = |plan: &PlannedRoute, _: Option<(WorldPosition, Vec3)>| {
            plan.points() == narrow.points()
        };
        let selected = probe
            .plan_static_obstruction_join(
                request,
                &evidence,
                &|| Instant::now() >= deadline,
                only_narrow,
            )
            .unwrap()
            .expect("valid mandatory-only incumbent must survive optional failure");
        assert_eq!(selected.plan().points(), narrow.points());
        assert_eq!(selected.checked_steps(), required);
        assert!(!selected.arrived());
        assert_eq!(probe.route_snapshot(), original);

        // Actual ring7 (sixth successfully planned candidate) is the stronger
        // candidate from the separate diagnostic. Risk denial after the mandatory prefix
        // must not be mistaken for an optional unknown geometry outcome.
        let stronger = make_plan(7);
        let stronger_probe = probe.isolated_probe(request.maximum_step);
        stronger_probe.install_route(stronger.clone(), request.current.point);
        let prefix = joined_replay_prefix(
            &stronger_probe,
            GroundPreviewRequest {
                current: request.current,
                maximum_step: request.maximum_step,
                acceptable_range: request.acceptable_range,
                use_3d_arrival: request.use_3d_arrival,
            },
            request.destination,
            36,
            None,
            deadline,
        );
        assert!(joined_replay_positive_prefix(&prefix, 36));
        let soft_cutoff = probe
            .plan_static_join_with_optional_cutoff(
                request,
                &evidence,
                &|| Instant::now() >= deadline,
                &|| true,
                |plan, _| plan.points() == stronger.points(),
            )
            .unwrap()
            .expect("soft optional cutoff must retain mandatory proof");
        assert_eq!(soft_cutoff.plan().points(), stronger.points());
        assert_eq!(soft_cutoff.checked_steps(), required);
        assert!(!soft_cutoff.arrived());
        assert_eq!(probe.route_snapshot(), original);
        let seen = std::cell::Cell::new(0);
        let allowed = |plan: &PlannedRoute, step: Option<(WorldPosition, Vec3)>| {
            if plan.points() != stronger.points() {
                return false;
            }
            if step.is_some() {
                seen.set(seen.get() + 1);
                return seen.get() <= required;
            }
            true
        };
        let rejected = probe
            .plan_static_obstruction_join(
                request,
                &evidence,
                &|| Instant::now() >= deadline,
                allowed,
            )
            .unwrap();
        // A hard caller cancellation must discard whatever was checked,
        // including a mandatory incumbent, regardless of optional status.
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let count = std::cell::Cell::new(0);
        let cancelled = probe.plan_static_obstruction_join(
            request,
            &evidence,
            &|| cancel.load(std::sync::atomic::Ordering::Relaxed) || Instant::now() >= deadline,
            |plan, step| {
                if plan.points() != stronger.points() {
                    return false;
                }
                if step.is_some() {
                    count.set(count.get() + 1);
                    if count.get() == required {
                        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                true
            },
        );
        assert!(matches!(
            cancelled,
            Err(NavigationError::RoutePlanningCancelled)
        ));
        assert_eq!(count.get(), required);
        assert_eq!(probe.route_snapshot(), original);
        assert!(
            seen.get() > required,
            "optional positive segment was not checked for risk"
        );
        assert!(
            rejected.is_none(),
            "explicit optional-segment risk denial invalidates the candidate"
        );
    }

    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn recorded_static_join_exact_scope_and_cancel_controls() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = lookahead_asset_controller(&root);
        let current = WorldPosition {
            map: 0,
            point: Vec3::new(-6163.5254, 348.91656, 399.89258),
            orientation: 2.1324124,
        };
        let destination = Vec3::new(-6448.7827, 515.212, 386.41687);
        let request = GroundStaticJoinRequest {
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
            current,
            destination,
            maximum_step: 0.7,
            acceptable_range: 3.,
            use_3d_arrival: false,
        };
        let plan = controller
            .plan_route_cancellable(current, destination, &|| false)
            .unwrap();
        controller.install_route(plan.clone(), current.point);
        // Warm exact static geometry before testing the unchanged rolling limit.
        let _ = controller.preview_current_ground_prefix(current, destination, 0.7, 3., false);
        let (failure, evidence) = controller.preview_current_ground_prefix_for_static_join(request);
        assert!(failure.unwrap_err().static_obstruction);
        let evidence = evidence.expect("actual static current cursor evidence");
        let original = controller.route_snapshot();
        assert!(matches!(
            controller.plan_static_obstruction_join(request, &evidence, &|| true, |_, _| panic!(
                "cancelled"
            )),
            Err(NavigationError::RoutePlanningCancelled)
        ));
        let changed = [
            GroundStaticJoinRequest {
                current: WorldPosition {
                    point: Vec3::new(current.point.x + 1., current.point.y, current.point.z),
                    ..current
                },
                ..request
            },
            GroundStaticJoinRequest {
                destination: Vec3::new(destination.x + 1., destination.y, destination.z),
                ..request
            },
            GroundStaticJoinRequest {
                context: GroundPreviewContext {
                    character: 2,
                    ..request.context
                },
                ..request
            },
            GroundStaticJoinRequest {
                maximum_step: 1.,
                ..request
            },
            GroundStaticJoinRequest {
                acceptable_range: 2.,
                use_3d_arrival: true,
                ..request
            },
        ];
        for changed in changed {
            assert!(
                controller
                    .plan_static_obstruction_join(changed, &evidence, &|| false, |_, _| panic!(
                        "stale scope"
                    ))
                    .unwrap()
                    .is_none()
            );
        }
        let foreign = controller.isolated_probe(0.7);
        foreign.install_route(plan.clone(), current.point);
        assert!(
            foreign
                .plan_static_obstruction_join(request, &evidence, &|| false, |_, _| panic!(
                    "foreign lane"
                ))
                .unwrap()
                .is_none()
        );
        let rejected_plans = std::cell::Cell::new(0);
        assert!(
            controller
                .plan_static_obstruction_join(request, &evidence, &|| false, |_, step| {
                    assert!(step.is_none());
                    rejected_plans.set(rejected_plans.get() + 1);
                    false
                })
                .unwrap()
                .is_none()
        );
        assert!(rejected_plans.get() > 0, "real planned risk rejection");
        let rejected_segments = std::cell::Cell::new(0);
        assert!(
            controller
                .plan_static_obstruction_join(request, &evidence, &|| false, |_, step| {
                    if step.is_some() {
                        rejected_segments.set(rejected_segments.get() + 1);
                        false
                    } else {
                        true
                    }
                })
                .unwrap()
                .is_none()
        );
        assert!(
            rejected_segments.get() > 0,
            "real checked segment risk rejection"
        );
        let accepted_plans = std::cell::Cell::new(0);
        let accepted_segments = std::cell::Cell::new(0);
        let fresh_state = GroundStaticJoinRequest {
            context: GroundPreviewContext {
                stamp: ValidityStamp {
                    state: wow_domain::StateRevision(1),
                    ..request.context.stamp
                },
                ..request.context
            },
            ..request
        };
        let selected = controller
            .plan_static_obstruction_join(fresh_state, &evidence, &|| false, |plan, step| {
                assert_eq!(plan.destination, destination);
                if let Some((from, to)) = step {
                    assert!(from.point != to);
                    accepted_segments.set(accepted_segments.get() + 1);
                } else {
                    accepted_plans.set(accepted_plans.get() + 1);
                }
                true
            })
            .unwrap()
            .expect("exact current scope with harmless state revision");
        assert!(accepted_plans.get() > 0 && accepted_segments.get() >= selected.checked_steps());
        assert!(selected.checked_steps() >= evidence.ahead + 18 || selected.arrived());
        assert_eq!(controller.route_snapshot(), original);
        let stale_during_plan = std::cell::Cell::new(false);
        assert!(
            controller
                .plan_static_obstruction_join(request, &evidence, &|| false, |_, step| {
                    if step.is_none() && !stale_during_plan.replace(true) {
                        lock_recover(&controller.route).as_mut().unwrap().index += 1;
                    }
                    true
                })
                .unwrap()
                .is_none()
        );
        assert!(stale_during_plan.get());
        lock_recover(&controller.route).as_mut().unwrap().index = evidence.index;
        assert_eq!(controller.route_snapshot(), original);
        // Model an advanced cursor at the same route revision, then restore
        // the original test cursor; the opaque witness may not follow it.
        {
            lock_recover(&controller.route).as_mut().unwrap().index += 1;
        }
        assert!(
            controller
                .plan_static_obstruction_join(request, &evidence, &|| false, |_, _| panic!(
                    "advanced cursor"
                ))
                .unwrap()
                .is_none()
        );
        controller.install_route(plan, current.point);
        assert!(
            controller
                .plan_static_obstruction_join(request, &evidence, &|| false, |_, _| panic!(
                    "retired revision"
                ))
                .unwrap()
                .is_none()
        );
        controller.clear_route();
        let (missing, evidence) = controller.preview_current_ground_prefix_for_static_join(request);
        assert!(matches!(
            missing,
            Err(GroundRoutePreviewFailure {
                error: NavigationError::RouteCursorMissing,
                ..
            })
        ));
        assert!(evidence.is_none());
    }

    #[test]
    fn static_join_proof_rejects_repeated_or_exact_reversing_steps() {
        let checked = [
            Vec3::new(0., 0., 0.),
            Vec3::new(1., 0., 0.),
            Vec3::new(2., 0., 0.),
        ];
        assert!(static_join_step_repeats(&checked, checked[0]));
        assert!(static_join_step_repeats(&checked, checked[2]));
        assert!(static_join_step_repeats(&checked, Vec3::new(1.5, 0., 0.)));
        assert!(!static_join_step_repeats(&checked, Vec3::new(2., 1., 0.)));
        assert!(!static_join_step_repeats(&checked, Vec3::new(3., 0., 0.)));
    }

    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn recorded_static_join_floor_and_missing_geometry_do_not_admit() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = lookahead_asset_controller(&root);
        // Exact earlier independently checked Quest380 via and actual caller
        // pose from the recorded .70 diagnostic. This is a fresh replay of
        // that one route, not a fabricated floor flag or a live position.
        let origin = WorldPosition {
            map: 0,
            point: Vec3::new(2056.7065, 1802.1163, 99.494705),
            orientation: 1.7620655,
        };
        let via = Vec3::new(2058.1343, 1810.2008, 104.64975);
        let destination = Vec3::new(2045.1, 1841.24, 107.0555);
        let plan = controller
            .plan_ground_route_via(origin, via, destination, &|| false)
            .unwrap();
        controller.install_route(plan.clone(), origin.point);
        let context = GroundPreviewContext {
            stamp: ValidityStamp::default(),
            character: 1,
        };
        let mut pose = origin;
        let mut floor = false;
        for _ in 0..64 {
            let request = GroundStaticJoinRequest {
                context,
                current: pose,
                destination,
                maximum_step: 0.7,
                acceptable_range: 2.,
                use_3d_arrival: true,
            };
            let (preview, evidence) =
                controller.preview_current_ground_prefix_for_static_join(request);
            if let Err(error) = preview {
                if error.error == NavigationError::FloorDiscontinuity {
                    assert!(!error.static_obstruction && evidence.is_none());
                    floor = true;
                    eprintln!("actual nonstatic floor failure at {pose:?}");
                    break;
                }
                if !error.static_obstruction {
                    assert!(evidence.is_none());
                }
            }
            let Ok(Some(step)) = controller.next_step_with_3d_arrival(
                pose,
                destination,
                2.,
                LocomotionMode::Ground,
                true,
            ) else {
                break;
            };
            joined_replay_advance_pose(&mut pose, step.next);
        }
        assert!(
            floor,
            "actual prior floor discontinuity must reproduce, no guessed static proof"
        );
        // Actual missing navigation/static geometry, not a synthetic positive.
        let unavailable = MovementController::new(TerrainSampler::new(root.join("maps")).unwrap());
        unavailable.install_route(plan, origin.point);
        let (_, evidence) =
            unavailable.preview_current_ground_prefix_for_static_join(GroundStaticJoinRequest {
                context,
                current: origin,
                destination,
                maximum_step: 0.7,
                acceptable_range: 2.,
                use_3d_arrival: true,
            });
        assert!(evidence.is_none());
    }

    #[test]
    #[ignore = "requires local extracted MMAP and VMAP assets"]
    fn recorded_graveyard_fence_replays_exact_blocked_corpse_departure() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap()
        .with_maximum_step(1.05);
        // TEST2 run1798253922305-36401, map0, movement1/rev1/cursor12,
        // sequence8: actual checked support existed, static fence rejected.
        let origin = WorldPosition {
            map: 0,
            point: Vec3::new(-6163.5254, 348.916_56, 399.892_58),
            orientation: 2.132_412_4,
        };
        let next = Vec3::new(-6164.1084, 349.785_92, 399.940_5);
        let target = Vec3::new(-6449.0825, 493.631_68, 386.312_56);
        let step = MovementStep {
            next,
            ground_heights: None,
            remaining: next.distance(target),
            remaining_basis: RouteDistanceBasis::ThreeD,
            remaining_target: target,
        };
        assert_eq!(
            controller.validate_local_geometry(
                controller.navigation.as_ref().unwrap(),
                origin,
                step
            ),
            Err(NavigationError::LocalGeometryBlocked)
        );
        let evidence = controller
            .geometry_snapshot()
            .expect("exact static geometry evidence");
        eprintln!("captured graveyard departure evidence: {evidence}");
        assert_eq!(evidence["static_clearance"], "blocked");
        assert_eq!(evidence["static_blocker"], "Dunmoroghstonefence01.m2.vmo");
    }

    #[test]
    #[ignore = "requires local extracted MMAP and VMAP assets"]
    fn recorded_northshire_basin_replays_exact_blocked_ground_step() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let c = MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap()
        .with_maximum_step(0.693_908);
        // TEST2 run 1798147992440-49132 sequence 3142, movement 61,
        // route revision 88/cursor 2. Reconstruct the *recorded* next
        // world-space waypoint, not a possibly different freshly planned cursor.
        let pose = WorldPosition {
            map: 0,
            point: Vec3::new(-8929.621, -158.2211, 81.138_14),
            orientation: 0.889_693_8,
        };
        let first = Vec3::new(-8928.993, -157.448_26, 81.495_186);
        let second = Vec3::new(-8928.679, -157.061_83, 81.493_225);
        let goal = Vec3::new(-8902.59, -162.606, 82.0223);
        let endpoint = Vec3::new(-8929.185, -157.683_69, 81.151_73);
        let nav = c.navigation.as_ref().unwrap();
        let exact = MovementStep {
            next: endpoint,
            ground_heights: None,
            remaining: goal.distance(endpoint),
            remaining_basis: RouteDistanceBasis::ThreeD,
            remaining_target: goal,
        };
        assert_eq!(
            c.validate_local_geometry(nav, pose, exact),
            Err(NavigationError::LocalGeometryBlocked)
        );
        let evidence = c.geometry_snapshot().unwrap();
        eprintln!("exact captured step evidence: {evidence}");
        assert_eq!(evidence["assessment"], "clear");
        assert_eq!(evidence["static_clearance"], "blocked");
        assert_eq!(evidence["static_blocker"], "Waterbasin.m2.vmo");
        let points = vec![pose.point, first, second];
        let samples = points.iter().map(|p| [p.x, p.y, p.z]).collect::<Vec<_>>();
        let surfaces = nav.route_surfaces(pose.map, &samples);
        c.install_route(
            planned_route(pose.map, goal, points, surfaces).unwrap(),
            pose.point,
        );
        let result = c.next_step_with_3d_arrival(pose, goal, 5., LocomotionMode::Ground, true);
        eprintln!(
            "captured cursor result: {result:?}; evidence: {:?}",
            c.geometry_snapshot()
        );
        assert_eq!(result, Err(NavigationError::LocalGeometryBlocked));
        c.clear_route();
        let fresh = c.plan_route_cancellable(pose, goal, &|| false).unwrap();
        eprintln!(
            "fresh route first points (not captured cursor): {:?}",
            &fresh.points()[..fresh.points().len().min(5)]
        );
        let original_route = c.route_snapshot();
        let original_geometry = c.geometry_snapshot();
        let failure = c
            .preview_ground_route_prefix(&fresh, pose, 0.693_908, 5., true, &|| false)
            .unwrap_err();
        assert_eq!(failure.error, NavigationError::LocalGeometryBlocked);
        assert!(failure.static_obstruction);
        let context = GroundPreviewContext {
            stamp: ValidityStamp::default(),
            character: 1,
        };
        let _ = c.remember_ground_obstruction(context, pose, &failure);
        assert!(c.recent_ground_obstruction(context, pose));
        assert!(!c.recent_ground_obstruction(
            GroundPreviewContext {
                character: 2,
                ..context
            },
            pose
        ));
        assert!(!c.recent_ground_obstruction(
            context,
            WorldPosition {
                point: Vec3::new(pose.point.x + 1., pose.point.y, pose.point.z),
                ..pose
            }
        ));
        lock_recover(&c.recent_obstruction)
            .as_mut()
            .unwrap()
            .recorded_at -= Duration::from_secs(31);
        assert!(!c.recent_ground_obstruction(context, pose));
        let retained = lock_recover(&c.recent_obstruction).expect("exact retained static witness");
        assert!(
            c.revalidate_ground_obstruction(retained, context, pose),
            "a later scoped retry needs fresh checked evidence, not a stale ranking memo"
        );
        assert!(!c.revalidate_ground_obstruction(
            retained,
            GroundPreviewContext {
                character: 2,
                ..context
            },
            pose
        ));
        assert!(!c.revalidate_ground_obstruction(
            retained,
            context,
            WorldPosition {
                point: Vec3::new(pose.point.x + 1., pose.point.y, pose.point.z),
                ..pose
            }
        ));
        assert_eq!(c.route_snapshot(), original_route);
        assert_eq!(c.geometry_snapshot(), original_geometry);
        assert_eq!(
            c.preview_ground_route_prefix(&fresh, pose, 0.693_908, 5., true, &|| true)
                .unwrap_err()
                .error,
            NavigationError::RoutePlanningCancelled
        );
        c.install_route(fresh, pose.point);
        let installed = c.route_snapshot();
        let rolling = c
            .preview_current_ground_prefix(pose, goal, 0.693_908, 5., true)
            .unwrap_err();
        assert!(rolling.static_obstruction);
        assert_eq!(c.route_snapshot(), installed);
        assert!(c.geometry_snapshot().is_none());
        eprintln!(
            "fresh first step: {:?}",
            c.next_step_with_3d_arrival(pose, goal, 5., LocomotionMode::Ground, true)
        );
    }

    #[test]
    #[ignore = "requires local extracted MMAP and VMAP assets"]
    fn recorded_inn_origin_uses_verified_contact_not_elevated_mesh() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let c = MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap();
        let pose = WorldPosition {
            map: 0,
            point: Vec3::new(-9478.034, 22.404127, 56.339386),
            orientation: 0.6432056,
        };
        let goal = Vec3::new(-9464.649, 16.400562, 57.811466);
        let route = c.plan_route_cancellable(pose, goal, &|| false).unwrap();
        c.install_route(route, pose.point);
        let (facing, revision) = c.local_vision_context(pose, goal).unwrap();
        // A cold asset load may consume the bounded first query; no claim of
        // complete collision coverage until a fresh frame provides evidence.
        let _ = c.sample_local_vision_for_route(pose, facing, revision);
        let frame = c
            .sample_local_vision_for_route(pose, facing, revision)
            .unwrap();
        eprintln!(
            "origin: {:?}, anchor: {:?}, openings: {:?}, verified: {:?}",
            frame.origin_support,
            frame.surface_anchor_z,
            frame.ranked_openings(),
            frame.ranked_verified_openings()
        );
        for row in 0..3 {
            eprintln!(
                "row {row}: {:?} | {:?} | {:?}",
                frame.cells[row], frame.ground_heights[row], frame.static_clearance[row]
            );
        }
        assert_eq!(frame.origin, pose);
        assert_eq!(
            frame.origin_support,
            crate::detour::VisionOriginSupport::VerifiedContact
        );
        assert!((frame.surface_anchor_z.unwrap() - 57.381126).abs() < 0.001);
        assert!(
            frame
                .cells
                .iter()
                .flatten()
                .any(|c| *c == crate::detour::VisionCell::Clear)
        );
    }

    #[test]
    #[ignore = "requires local extracted MMAP and VMAP assets"]
    fn recorded_inn_short_recovery_uses_checked_first_step_and_rejects_obstacles() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let c = MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap();
        let pose = WorldPosition {
            map: 0,
            point: Vec3::new(-9478.034, 22.404127, 56.339386),
            orientation: 0.6432056,
        };
        let original = c.route_snapshot();
        let result = c
            .plan_short_obstruction_recovery(pose, 0., &|| false, |_, _| true)
            .unwrap()
            .expect("checked short first step");
        assert_eq!(c.route_snapshot(), original);
        assert!(c.geometry_snapshot().is_none());
        let (goal, plan) = result;
        eprintln!("selected recovery goal: {goal:?}");
        c.install_route(plan, pose.point);
        assert!(
            c.clone()
                .with_maximum_step(0.7)
                .next_step(pose, goal, 0.05, LocomotionMode::Ground)
                .unwrap()
                .is_some()
        );
        for angle in [std::f32::consts::FRAC_PI_4, std::f32::consts::FRAC_PI_2] {
            let requested = WorldPosition {
                point: Vec3::new(
                    pose.point.x + 0.7 * angle.cos(),
                    pose.point.y + 0.7 * angle.sin(),
                    57.381126,
                ),
                ..pose
            };
            let target = c.project_grounded_waypoint(requested).unwrap().point;
            let route = c.plan_route_cancellable(pose, target, &|| false).unwrap();
            c.install_route(route, pose.point);
            assert_eq!(
                c.clone().with_maximum_step(0.7).next_step(
                    pose,
                    target,
                    0.05,
                    LocomotionMode::Ground
                ),
                Err(NavigationError::LocalGeometryBlocked)
            );
        }
        assert!(
            c.plan_short_obstruction_recovery(pose, 0., &|| false, |_, _| false)
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            c.plan_short_obstruction_recovery(pose, 0., &|| true, |_, _| panic!(
                "cancelled candidate must not reach risk check"
            )),
            Err(NavigationError::RoutePlanningCancelled)
        ));
    }

    #[test]
    #[ignore = "requires retained regenerated Goldshire MMAP assets"]
    fn recorded_stair_edge_structural_departure() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let c = MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap();
        let pose = WorldPosition {
            map: 0,
            point: Vec3::new(-9_478.273, 22.210_49, 56.66531),
            orientation: 0.,
        };
        let landing = Vec3::new(-9477.685, 22.304, 56.339386);
        let goal = Vec3::new(-9460.3, 31.9389, 57.0494);
        let _ = c.structural_departure_surface(pose, landing);
        let verified = c.structural_departure_surface(pose, landing);
        eprintln!("exact departure: {verified:?}");
        let surface = verified.expect("exact verified WMO-to-MMAP support departure");
        let d = StructuralSupportDeparture {
            origin: pose,
            landing,
            surface,
        };
        assert!(
            c.clone()
                .with_maximum_step(0.7)
                .validate_structural_departure(pose, d)
                .is_ok()
        );
        assert!(
            c.clone()
                .with_maximum_step(0.3)
                .validate_structural_departure(pose, d)
                .is_err()
        );
        assert!(c.confirms_structural_landing(
            WorldPosition {
                point: landing,
                ..pose
            },
            d
        ));
        assert!(!c.confirms_structural_landing(pose, d));
        assert!(
            c.validate_structural_departure(
                WorldPosition {
                    point: Vec3 {
                        z: pose.point.z + 0.1,
                        ..pose.point
                    },
                    ..pose
                },
                d
            )
            .is_err()
        );
        let route = c
            .plan_route_cancellable(
                WorldPosition {
                    point: landing,
                    ..pose
                },
                goal,
                &|| false,
            )
            .unwrap();
        assert!(route.integrity_issue().is_none());
        let result = c
            .plan_structural_departure(pose, goal, &|| false, |_, _| true)
            .unwrap();
        eprintln!(
            "selected structural departure: {:?}",
            result.as_ref().map(|(d, _)| d.landing())
        );
        assert!(result.is_some());
        assert!(
            c.plan_structural_departure(pose, goal, &|| false, |_, _| false)
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            c.plan_structural_departure(pose, goal, &|| true, |_, _| panic!(
                "cancelled proof cannot reach risk"
            )),
            Err(NavigationError::RoutePlanningCancelled)
        ));
        assert!(
            c.plan_structural_departure(
                WorldPosition {
                    point: landing,
                    ..pose
                },
                goal,
                &|| false,
                |_, _| true
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn local_vision_context_uses_the_matching_cursor_without_mutation() {
        let directory = std::env::temp_dir();
        let controller = MovementController::new(TerrainSampler::new(directory).unwrap());
        let current = WorldPosition {
            map: 1,
            point: Vec3::new(0., 0., 0.),
            orientation: 0.,
        };
        let destination = Vec3::new(10., 0., 0.);
        assert_eq!(
            controller.local_vision_context(current, destination),
            Some((0., None))
        );
        assert!(controller.sample_local_vision(current, 0.).is_none());
        let path = vec![
            current.point,
            Vec3::new(0., 3., 0.),
            Vec3::new(10., 3., 0.),
            destination,
        ];
        let planned = planned_route(current.map, destination, path, vec![None; 4]).unwrap();
        controller.install_route(planned, current.point);
        let snapshot = controller.route_snapshot();
        let heading = controller
            .local_vision_context(current, destination)
            .unwrap();
        assert!((heading.0 - std::f32::consts::FRAC_PI_2).abs() < 0.001);
        assert_eq!(heading.1, Some(1));
        assert_eq!(controller.route_snapshot(), snapshot);
        assert_eq!(
            controller.local_vision_context(current, Vec3::new(20., 0., 0.)),
            Some((0., None)),
        );
        controller.clear_route();
        assert_eq!(
            controller.local_vision_context(current, destination),
            Some((0., None))
        );
        assert_eq!(
            controller.local_vision_context(current, current.point),
            None
        );
    }

    #[test]
    fn local_vision_floor_reference_requires_the_requested_route_revision() {
        let directory = std::env::temp_dir();
        let controller = MovementController::new(TerrainSampler::new(directory).unwrap());
        let current = WorldPosition {
            map: 1,
            point: Vec3::new(0., 0., 5.),
            orientation: 0.,
        };
        let old_destination = Vec3::new(10., 0., 10.);
        let old_route = planned_route(
            1,
            old_destination,
            vec![current.point, old_destination],
            vec![None; 2],
        )
        .unwrap();
        controller.install_route(old_route, current.point);
        let old_revision = controller
            .local_vision_context(current, old_destination)
            .unwrap()
            .1;
        assert!(old_revision.is_some());
        assert_eq!(
            controller.local_vision_route_positions(current, old_revision),
            Some(vec![[0., 0., 5.], [10., 0., 10.]])
        );

        // Old cursor is close enough spatially, but its floor reference
        // belongs to a different destination and must not bias this fan.
        let other_destination = Vec3::new(0., 15., 5.);
        let (_, no_route_revision) = controller
            .local_vision_context(current, other_destination)
            .unwrap();
        assert_eq!(no_route_revision, None);
        assert_eq!(
            controller.local_vision_route_positions(current, no_route_revision),
            Some(vec![[0., 0., 5.]])
        );

        let other_route = planned_route(
            1,
            other_destination,
            vec![current.point, other_destination],
            vec![None; 2],
        )
        .unwrap();
        controller.install_route(other_route, current.point);
        assert_eq!(
            controller.local_vision_route_positions(current, old_revision),
            None
        );
        let new_revision = controller
            .local_vision_context(current, other_destination)
            .unwrap()
            .1;
        assert_ne!(new_revision, old_revision);
        assert_eq!(
            controller.local_vision_route_positions(current, new_revision),
            Some(vec![[0., 0., 5.], [0., 15., 5.]])
        );
        controller.clear_route();
        assert_eq!(
            controller.local_vision_route_positions(current, new_revision),
            None
        );
    }

    #[test]
    fn local_vision_with_missing_tiles_stays_unknown() {
        let directory = std::env::temp_dir();
        let controller = MovementController::new_with_mmaps(
            TerrainSampler::new(&directory).unwrap(),
            &directory,
        )
        .unwrap();
        let current = WorldPosition {
            map: 9999,
            point: Vec3::new(0., 0., 0.),
            orientation: 0.,
        };
        let frame = controller.sample_local_vision(current, 0.).unwrap();
        assert!(
            frame
                .cells
                .iter()
                .flatten()
                .all(|cell| *cell == crate::detour::VisionCell::Unknown)
        );
        assert!(!frame.verified_center_blocked());
        assert!(frame.preferred_opening().is_none());
    }

    #[test]
    fn local_assessments_have_distinct_results() {
        use crate::detour::LocalRouteAssessment::*;
        use NavigationError::*;
        for (assessment, expected) in [
            (Clear, Ok(())),
            (Blocked, Err(LocalGeometryBlocked)),
            (Unknown, Err(LocalGeometryUnknown)),
            (Stale, Err(LocalGeometryStale)),
            (UnsafeDrop, Err(FloorDiscontinuity)),
        ] {
            assert_eq!(
                MovementController::validate_assessment(assessment),
                expected
            );
        }
    }

    #[test]
    fn cancelled_via_route_does_not_project_the_waypoint() {
        let scratch = std::env::temp_dir();
        let controller =
            MovementController::new_with_mmaps(TerrainSampler::new(&scratch).unwrap(), &scratch)
                .unwrap();
        let result = controller.plan_ground_route_via(
            WorldPosition::default(),
            Vec3::new(f32::NAN, 0.0, 0.0),
            Vec3::new(10.0, 0.0, 0.0),
            &|| true,
        );
        assert!(matches!(
            result,
            Err(NavigationError::RoutePlanningCancelled)
        ));
    }

    #[test]
    fn route_planning_deadline_precedes_work_without_sleeping() {
        let started_at = Instant::now() - ROUTE_PLANNING_DEADLINE;
        let result = within_route_planning_budget::<()>(&|| false, started_at, |_| {
            panic!("expired route should not start work")
        });
        assert_eq!(result, Err(NavigationError::RoutePlanningDeadlineExceeded));
    }

    #[test]
    fn cancellation_during_route_planning_rejects_even_a_successful_result() {
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let result = within_route_planning_budget(
            &|| cancelled.load(Ordering::Relaxed),
            Instant::now(),
            |route_cancelled| {
                assert!(!route_cancelled());
                cancelled.store(true, Ordering::Relaxed);
                assert!(route_cancelled());
                Ok(())
            },
        );
        assert_eq!(result, Err(NavigationError::RoutePlanningCancelled));
    }

    #[test]
    fn planner_preserves_wrapped_detour_causes() {
        use crate::detour::NavigationError as Cause;
        for cause in [
            Cause::Disconnected { explored: Some(12) },
            Cause::SearchLimit {
                expanded_nodes: 8,
                limit: 8,
            },
            Cause::NoRoute {
                detail: "missing corridor".into(),
            },
        ] {
            let error = anyhow::Error::new(cause.clone()).context("planning");
            assert_eq!(
                within_route_planning_budget::<()>(&|| false, Instant::now(), |_| {
                    Err(error.into())
                }),
                Err(NavigationError::Detour(cause))
            );
        }
    }

    #[test]
    fn ground_step_distinguishes_vertical_only_movement_from_arrival() {
        let step = |use_3d| {
            next_step_with_3d_arrival(
                Vec3::new(1.0, 2.0, 3.0),
                Vec3::new(1.0, 2.0, 5.0),
                1.0,
                0.5,
                LocomotionMode::Ground,
                use_3d,
            )
        };
        assert!(matches!(
            step(true),
            Err(NavigationError::VerticalOnlyMovement)
        ));
        assert!(matches!(step(false), Ok(None)));
    }

    #[test]
    fn intermediate_points_preserve_pace_and_final_target_preserves_range() {
        let terrain = TerrainSampler::new(std::env::temp_dir()).unwrap();
        let controller = MovementController::new(terrain).with_maximum_step(0.7);
        let step = |x, last| {
            controller
                .routed_ground_step(
                    WorldPosition::default(),
                    Vec3::new(x, 0., 0.),
                    last,
                    0.65,
                    true,
                )
                .unwrap()
                .unwrap()
                .next
                .x
        };
        for x in [0.71, 0.75, 1.0, 1.25] {
            assert!((step(x, false) - 0.7).abs() < 0.001);
        }
        assert_eq!(step(0.4, false), 0.4);
        assert!((step(1.0, true) - 0.35).abs() < 0.001);
    }

    #[test]
    fn route_planning_admission_is_bounded_across_controller_clones() {
        let maps_dir = std::env::temp_dir().join(format!(
            "wow-navigation-controller-test-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        std::fs::create_dir_all(&maps_dir).unwrap();
        let terrain = TerrainSampler::new(&maps_dir).unwrap();
        let controller = MovementController::new(terrain);
        let clone = controller.clone();
        let permit = controller.try_acquire_route_planning_slot().unwrap();
        assert_eq!(
            clone.try_acquire_route_planning_slot().unwrap_err(),
            NavigationError::RoutePlannerBusy
        );
        drop(permit);
        assert!(clone.try_acquire_route_planning_slot().is_ok());
        std::fs::remove_dir_all(maps_dir).unwrap();
    }

    #[test]
    fn path_straightness_creates_bounded_waypoint_variants_only_for_long_routes() {
        let start = Vec3::new(0.0, 0.0, 0.0);
        let short = Vec3::new(19.9, 0.0, 0.0);
        let long = Vec3::new(30.0, 0.0, 0.0);
        assert!(routine_route_waypoints(start, long, 1.0).is_none());
        assert!(routine_route_waypoints(start, short, 0.5).is_none());

        let variants = routine_route_waypoints(start, long, 0.5).unwrap();
        assert_eq!(variants[0].x, 15.0);
        assert_eq!(variants[1].x, 15.0);
        assert_eq!(variants[0].y, -6.0);
        assert_eq!(variants[1].y, 6.0);
        assert!(
            variants
                .iter()
                .all(|point| point.distance(Vec3::new(15.0, 0.0, 0.0)) <= 12.0)
        );
    }

    #[test]
    fn shortened_ground_step_samples_its_own_floor_and_never_relaxes_discontinuity() {
        let from = Vec3::default();
        let proposed = Vec3::new(1., 0., 0.);
        let slope = |point: Vec3| point.x * point.x;
        let mut probes = Vec::new();
        let next = budgeted_ground_contact(from, proposed, 1., |point| {
            probes.push(point);
            Ok(slope(point))
        })
        .unwrap();
        assert_eq!(probes.first(), Some(&proposed));
        assert_eq!(probes.last().map(|p| p.x), Some(next.x));
        assert!(probes.len() > 1);
        assert_eq!(next.z, slope(next));
        assert!(from.distance(next) <= 1.);
        let mut cliff_probes = 0;
        assert_eq!(
            budgeted_ground_contact(from, proposed, 1., |_| {
                cliff_probes += 1;
                Ok(4.0)
            }),
            Err(NavigationError::FloorDiscontinuity)
        );
        assert_eq!(
            cliff_probes, 1,
            "do not attempt to pass the existing discontinuity limit"
        );
    }

    #[test]
    fn ground_discontinuity_diagnostics_preserve_signed_delta_without_fabricated_geometry() {
        let terrain = TerrainSampler::new(std::env::temp_dir()).unwrap();
        let controller = MovementController::new(terrain);
        let current = WorldPosition {
            map: 1,
            point: Vec3::new(10., 20., 30.),
            orientation: 0.,
        };
        let probe = Vec3::new(11., 20., 30.);
        for floor in [34.0, 26.0] {
            controller.record_ground_contact_discontinuity(current, probe, floor);
            let record = controller.geometry_snapshot().unwrap();
            assert_eq!(record["assessment"], "floor_discontinuity");
            assert!(record["samples"].is_null());
            assert!(record["probes"].is_null());
            let contact = &record["ground_contact_failure"];
            assert_eq!(contact["sampled_floor_z"], floor);
            assert_eq!(contact["vertical_delta_yards"], floor - current.point.z);
            assert_eq!(
                contact["maximum_vertical_delta_yards"],
                MAX_GROUND_VERTICAL_STEP
            );
        }
    }

    #[test]
    fn terrain_only_steps_stay_on_sampled_slope_inside_full_movement_budget() {
        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let fixture =
            Fixture(std::env::temp_dir().join(format!("wow-nav-slope-{}", std::process::id())));
        std::fs::create_dir(&fixture.0).unwrap();
        let mut tile = vec![0u8; 60];
        tile[0..4].copy_from_slice(b"MAPS");
        tile[4..8].copy_from_slice(&9u32.to_le_bytes());
        tile[20..24].copy_from_slice(&44u32.to_le_bytes());
        tile[24..28].copy_from_slice(&(16u32 + (129 * 129 + 128 * 128) * 4).to_le_bytes());
        tile[44..48].copy_from_slice(b"MHGT");
        tile[56..60].copy_from_slice(&256.0f32.to_le_bytes());
        for row in 0..129 {
            for _ in 0..129 {
                tile.extend_from_slice(&(row as f32 * 2.0).to_le_bytes());
            }
        }
        for row in 0..128 {
            for _ in 0..128 {
                tile.extend_from_slice(&(row as f32 * 2.0 + 1.0).to_le_bytes());
            }
        }
        std::fs::write(
            crate::terrain::map_tile_path(&fixture.0, 0, -20., -20.).unwrap(),
            tile,
        )
        .unwrap();
        let terrain = TerrainSampler::new(&fixture.0).unwrap();
        let current = WorldPosition {
            map: 0,
            point: Vec3::new(-20., -20., terrain.ground_height(0, -20., -20.).unwrap()),
            orientation: 0.,
        };
        let controller = MovementController::new(terrain.clone()).with_maximum_step(1.0);
        for goal_x in [-30., -10.] {
            let goal = Vec3::new(
                goal_x,
                -20.,
                terrain.ground_height(0, goal_x, -20.).unwrap(),
            );
            let step = controller
                .next_step(current, goal, 0., LocomotionMode::Ground)
                .expect("ordinary slope should allow a shorter grounded step")
                .unwrap();
            assert!(
                (step.next.x - current.point.x).abs() > 0.5,
                "the route must make real horizontal progress"
            );
            assert_eq!(
                step.next.z,
                terrain.ground_height(0, step.next.x, step.next.y).unwrap()
            );
            assert!(
                step.next.distance(current.point) <= 1.0,
                "replacing Z must not exceed the full step budget: {step:?}"
            );
        }
    }

    #[test]
    fn ground_does_not_invent_z_without_terrain() {
        let s = next_step(
            Vec3::new(0.0, 0.0, 10.0),
            Vec3::new(10.0, 0.0, 30.0),
            1.5,
            0.0,
            LocomotionMode::Ground,
        )
        .unwrap()
        .unwrap();
        assert_eq!(s.next.z, 10.0);
    }

    #[test]
    fn ground_search_can_continue_when_xy_is_close_but_3d_distance_is_outside_range() {
        let current = Vec3::new(0.0, 0.0, 0.0);
        let destination = Vec3::new(3.0, 0.0, 10.0);

        assert!(
            next_step(current, destination, 1.0, 5.0, LocomotionMode::Ground)
                .unwrap()
                .is_none()
        );

        let step =
            next_step_with_3d_arrival(current, destination, 1.0, 5.0, LocomotionMode::Ground, true)
                .unwrap()
                .unwrap();
        assert!(step.remaining > 5.0);
        assert!(step.next.x > current.x);
    }

    #[test]
    fn short_steps_do_not_overshoot_or_oscillate() {
        let from = Vec3::default();
        let nearby = Vec3::new(0.125, 0.0, 0.0);
        for mode in [LocomotionMode::Ground, LocomotionMode::Flight] {
            let result = next_step(from, nearby, 1.0, 0.0, mode).unwrap().unwrap();
            assert_eq!(result.next, nearby);
        }
        let elevated = Vec3::new(0.125, 0.0, 5.0);
        let step =
            next_step_with_3d_arrival(from, elevated, 1.0, 1.0, LocomotionMode::Ground, true)
                .unwrap()
                .unwrap();
        assert_eq!(step.next, nearby);
    }

    #[test]
    fn movement_rejects_unrepresentable_remaining_distance() {
        let from = Vec3::new(-f32::MAX, 0.0, 0.0);
        let to = Vec3::new(f32::MAX, 0.0, 0.0);
        for mode in [LocomotionMode::Ground, LocomotionMode::Flight] {
            assert_eq!(
                next_step(from, to, 1.0, 0.0, mode),
                Err(NavigationError::InvalidCoordinate)
            );
        }
    }

    #[test]
    fn route_lookahead_cannot_skip_reversals_or_stacked_floors() {
        let from = Vec3::default();
        assert!(!should_skip_dense_collinear_waypoint(
            from,
            Vec3::new(2.0, 0.0, 0.0),
            Vec3::new(1.0, 0.0, 0.0)
        ));
        assert!(!should_skip_dense_collinear_waypoint(
            from,
            Vec3::new(0.0, 0.0, 2.0),
            Vec3::new(1.0, 0.0, 2.0)
        ));
    }

    #[test]
    fn flight_advances_z() {
        let s = next_step(
            Vec3::new(0.0, 0.0, 10.0),
            Vec3::new(10.0, 0.0, 30.0),
            1.5,
            0.0,
            LocomotionMode::Flight,
        )
        .unwrap()
        .unwrap();
        assert!(s.next.z > 10.0);
    }
    #[test]
    fn flight_needs_server_authorized_controlled_mover() {
        assert_eq!(
            LocomotionMode::from_server_flags(true, MOVEMENTFLAG_FLYING),
            LocomotionMode::Flight
        );
        assert_eq!(
            LocomotionMode::from_server_flags(false, MOVEMENTFLAG_FLYING),
            LocomotionMode::Ground
        );
    }
    #[test]
    fn dense_collinear_route_points_are_skipped() {
        assert!(should_skip_dense_collinear_waypoint(
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(0.25, 0.0, 0.0),
            Vec3::new(2.0, 0.0, 0.0)
        ));
    }
    #[test]
    fn route_corner_is_not_cut_by_lookahead() {
        assert!(!should_skip_dense_collinear_waypoint(
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(1.0, 0.0, 0.0),
            Vec3::new(1.0, 1.0, 0.0)
        ));
    }
    #[test]
    fn routed_height_interpolates_on_navmesh_segment() {
        let z = route_segment_height(
            Vec3::new(0.0, 0.0, 10.0),
            Vec3::new(10.0, 0.0, 20.0),
            Vec3::new(2.5, 0.0, 10.0),
        );
        assert!((z - 12.5).abs() < 0.001);
    }
    #[test]
    fn terrain_refinement_preserves_tunnels_and_stacked_floors() {
        assert_eq!(refine_ground_height(391.23, 390.867), 390.867);
        assert_eq!(refine_ground_height(426.4, 486.8), 426.4);
        assert_eq!(refine_ground_height(412.0, 395.0), 412.0);
    }

    #[test]
    fn routed_height_preserves_stacked_floor_instead_of_raw_terrain() {
        let z = route_segment_height(
            Vec3::new(0.0, 0.0, -30.0),
            Vec3::new(10.0, 0.0, -28.0),
            Vec3::new(5.0, 0.0, -30.0),
        );
        assert!((z + 29.0).abs() < 0.001);
    }
}
