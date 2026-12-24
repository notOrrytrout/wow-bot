use crate::{
    NavigationError, TerrainSampler,
    detour::{
        LocalGeometrySample, LocalRouteAssessment, LocalVisionFrame, NavigationData, RouteSurface,
        SurfaceProbe, local_segment_points, local_vision_points, nearby_route_height,
    },
    vmap::StaticClearance,
};
use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;
use wow_domain::{Vec3, WorldPosition};

const MOVEMENTFLAG_FALLING: u32 = 0x0000_1000;
const MOVEMENTFLAG_FALLING_FAR: u32 = 0x0000_2000;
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
        self == Self::Ground && flags & (MOVEMENTFLAG_FALLING | MOVEMENTFLAG_FALLING_FAR) != 0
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
    pub remaining: f32,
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
}

impl RouteCursor {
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
}

fn route_length(points: &[[f32; 3]]) -> f32 {
    points.windows(2).fold(0.0, |length, pair| {
        let dx = pair[1][0] - pair[0][0];
        let dy = pair[1][1] - pair[0][1];
        let dz = pair[1][2] - pair[0][2];
        length + dx.hypot(dy).hypot(dz)
    })
}

fn routine_route_waypoints(start: Vec3, destination: Vec3, straightness: f32) -> Option<[Vec3; 2]> {
    let dx = destination.x - start.x;
    let dy = destination.y - start.y;
    let distance = dx.hypot(dy);
    if !distance.is_finite() || distance < 20.0 || straightness >= 1.0 {
        return None;
    }
    let offset = (1.0 - straightness) * 12.0;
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
    })
}

impl PlannedRoute {
    pub fn points(&self) -> &[Vec3] {
        &self.points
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
        }
    }

    pub fn with_maximum_step(mut self, value: f32) -> Self {
        if value.is_finite() && value > 0.0 {
            self.maximum_step = value;
        }
        self
    }

    pub fn route_snapshot(&self) -> Option<serde_json::Value> {
        let guard = lock_recover(&self.route);
        let route = guard.as_ref()?;
        let start = route.index.min(route.points.len());
        let end = (start + 128).min(route.points.len());
        Some(
            serde_json::json!({"map":route.map,"revision":route.revision,"destination":route.destination,"index":start,
            "point_count":route.points.len(),"waypoints":&route.points[start..end],"truncated":end<route.points.len()}),
        )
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
        // Keep the exact same assets and validation, but isolate provisional
        // route cursor and evidence from the lane's installed route.
        let mut probe = self.clone().with_maximum_step(0.7);
        probe.route = Default::default();
        probe.route_revision = Default::default();
        probe.geometry = Default::default();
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
        for fraction in [0.6, 0.4, 0.25] {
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
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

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
