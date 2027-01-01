mod entrance;
mod floor_transition;
mod shortcuts;
pub use entrance::{EntranceCatalog, EntranceHint, EntranceSurveySite};
pub use floor_transition::{
    FLOOR_TRANSITION_CONTACT_RANGE, FloorTransitionHint, FloorTransitionSelection,
};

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
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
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
const LOCAL_VISION_MAX_DROP_YARDS: f32 = 2.5;
pub const MAX_CONCURRENT_ROUTE_PLANS: usize = 1;
// A shared liveness bound for each route-planning batch. Individual graph
// searches and local probes also have their own node/candidate caps.
const MAX_ROUTE_PLANNING_CHECKPOINTS: u64 = 1_000_000;
#[derive(Default)]
struct PlanningWork {
    checked: AtomicU64,
}
impl PlanningWork {
    fn take_checkpoint(&self) -> bool {
        self.checked.fetch_add(1, Ordering::Relaxed) < MAX_ROUTE_PLANNING_CHECKPOINTS
    }
    #[cfg(test)]
    fn exhausted(&self) -> bool {
        self.checked.load(Ordering::Relaxed) > MAX_ROUTE_PLANNING_CHECKPOINTS
    }
}
#[cfg(test)]
use std::time::Duration;
// Offline replay harness only; never a gameplay work limit.
#[cfg(test)]
const FIXTURE_PLANNING_GUARD: Duration = Duration::from_secs(12);
const LOCAL_CONNECTOR_CELL: f32 = 2.;
const LOCAL_CONNECTOR_GRID: f32 = 0.5;
const LOCAL_CONNECTOR_END_RANGE: f32 = 0.15;
// Existing routed waypoint contact snap (not an interaction/arrival range).
const ROUTED_WAYPOINT_CONTACT_EPSILON: f32 = 0.01;

pub fn checked_horizon_contact_matches(actual: Vec3, endpoint: Vec3) -> bool {
    actual.distance(endpoint) < ROUTED_WAYPOINT_CONTACT_EPSILON
}

/// Same reached-waypoint predicate used by the exact connector cursor.
pub fn checked_ground_waypoint_reached(actual: Vec3, waypoint: Vec3) -> bool {
    actual.distance(waypoint) <= LOCAL_CONNECTOR_END_RANGE
}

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

// exact ordinary capped-contact trap proof. No contact receipt.
#[derive(Clone, Debug)]
pub struct CheckedContactSplit {
    successor: Option<(Arc<()>, Vec<Vec3>)>,
    request: GroundStaticJoinRequest,
    pub revision: u64,
    pub index: usize,
    pub contact: Vec3,
    pub onward: Vec3,
    pub short: MovementStep,
    pub assets: VisionAssetEvidence,
}

/// One exact skipped checked contact, bound to the installed route cursor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CheckedTurnResidual {
    pub revision: u64,
    pub index: usize,
    pub contact: Vec3,
    pub onward: Vec3,
    /// A precision contact held at the current cursor, not a skipped corner.
    pub pre_advance: bool,
}

/// A single elevation resolver with distinct evidence contracts. Choosing a
/// Z is never by itself a collision/grade/connected-support proof.
enum GroundZMode<'a> {
    AuthoredWaypoint,
    ProjectedWaypoint,
    MapMarker,
    TerrainOnly,
    RoutedContact {
        current: WorldPosition,
        navigation: Option<&'a NavigationData>,
        route_reference: Option<(Vec3, [Option<RouteSurface>; 2])>,
    },
    PhysicalSupport(crate::vmap::GroundAgent),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GroundZEvidence {
    MeshProjection,
    Terrain,
    VmapSupport,
    TerrainRefinement,
    RouteReference,
}

#[derive(Clone, Copy, Debug)]
struct ResolvedGroundZ {
    point: Vec3,
    reference_z: f32,
    evidence: GroundZEvidence,
}

const GROUND_PREVIEW_HORIZON_YARDS: f32 = 10.0;
const GROUND_PREVIEW_MAX_STEPS: usize = 24;
#[cfg(test)]
const GROUND_ROLLING_PREVIEW_BUDGET: Duration = Duration::from_millis(35);
const ROOM_ARC_BINS: [f32; 2] = [2.5, 5.0];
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
    exit_steps: Option<&'a mut Vec<Vec3>>,
    max_steps: Option<usize>,
    measure_room: bool,
    join_trace: Option<&'a mut GroundJoinTrace>,
}

struct GroundJoinTrace {
    last: [WorldPosition; 4],
    first: Option<Vec3>,
    count: usize,
    all_positive: bool,
}
impl GroundJoinTrace {
    fn new(origin: WorldPosition) -> Self {
        Self {
            last: [origin; 4],
            first: None,
            count: 0,
            all_positive: true,
        }
    }
    fn record(&mut self, pose: WorldPosition, positive: bool) {
        if self.count == 0 && positive {
            self.first = Some(pose.point);
        }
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
    /// A checked local prefix ended; the original route goal is unchanged.
    ConnectorEnd,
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

impl GroundRoutePreviewFailure {
    /// Exact blocked segment `(from, to)` when a checked preview stopped on
    /// static geometry. Read-only hint for local lateral bypass planning.
    pub fn blocked_segment(&self) -> Option<(WorldPosition, Vec3)> {
        self.segment
    }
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

/// Preference among steps that passed the caller's risk and history checks.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RecoveryDeparture {
    Retreat,
    Preferred,
}

/// A refinement is a candidate proposal only. At least one bracket endpoint
/// must have actual support and body evidence from this recovery search.
/// Missing proof is not a collision; equal clear endpoints add no observed
/// body-clearance boundary. Separating endpoints can bound a narrow clear exit.
fn short_recovery_refines_band(
    left: Option<StaticClearance>,
    right: Option<StaticClearance>,
) -> bool {
    let positive = |e| {
        matches!(
            e,
            Some(StaticClearance::Clear | StaticClearance::Separating)
        )
    };
    (positive(left) || positive(right))
        && !(left == Some(StaticClearance::Clear) && right == Some(StaticClearance::Clear))
}

/// The exact first route step had positive support and strict separating
/// static geometry, not Clear. This allows only fresh short-recovery
/// planning, never ordinary horizon admission.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GroundSeparationWitness {
    request: GroundStaticJoinRequest,
    step: MovementStep,
}

impl GroundSeparationWitness {
    pub fn matches(self, context: GroundPreviewContext, pose: WorldPosition, goal: Vec3) -> bool {
        self.request.context.matches(context)
            && self.request.current.map == pose.map
            && self.request.current.point == pose.point
            && self.request.destination == goal
    }

    pub fn context(self) -> GroundPreviewContext {
        self.request.context
    }
}

/// An ordinary candidate rejected by a positively witnessed local obstruction.
/// Only the exact preview that checked this concrete route can construct it.
pub struct BlockedGroundCandidate {
    scope: Weak<Mutex<Option<RouteCursor>>>,
    request: GroundStaticJoinRequest,
    base: PlannedRoute,
    failure: GroundRoutePreviewFailure,
}

impl BlockedGroundCandidate {
    pub fn base_route(&self) -> &PlannedRoute {
        &self.base
    }
    pub fn rejection_identity(&self) -> serde_json::Value {
        serde_json::json!({"route":self.base.rejection_identity(),"origin":self.request.current,
            "goal":self.request.destination,"stamp":self.request.context.stamp,
            "character":self.request.context.character,"maximum_step":self.request.maximum_step,
            "acceptable_range":self.request.acceptable_range,"blocked_segment":self.failure.segment,
            "error":format!("{:?}",self.failure.error),"measurement":self.failure.measurement})
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroundDepartureCompletion {
    Selected,
    Exhausted,
}

/// Negative-only evidence of one attempted departure from a freshly
/// confirmed exact static edge. Asset changes cannot retain suppression.
#[derive(Clone, Debug)]
pub struct GroundDepartureWitness {
    context: GroundPreviewContext,
    origin: WorldPosition,
    blocked_next: Vec3,
    destination: Vec3,
    acceptable_range: f32,
    use_3d_arrival: bool,
    maximum_step: f32,
    completion: Option<GroundDepartureCompletion>,
    assets: VisionAssetEvidence,
}
impl GroundDepartureWitness {
    pub fn current(&self, context: GroundPreviewContext, origin: WorldPosition) -> bool {
        self.context.matches(context) && self.origin == origin && self.assets.current()
    }

    pub fn completion(&self) -> Option<GroundDepartureCompletion> {
        self.completion
    }

    /// The lane separately scopes history by owner/character/map/permission.
    /// Objective reissues and direction changes do not refresh this edge.
    pub fn same_obstruction(&self, other: &Self) -> bool {
        self.completion.is_some_and(|outcome| {
            outcome == GroundDepartureCompletion::Selected
                || (self.destination == other.destination
                    && self.acceptable_range == other.acceptable_range
                    && self.use_3d_arrival == other.use_3d_arrival
                    && self.maximum_step == other.maximum_step)
        }) && self.origin.map == other.origin.map
            && self.origin.point == other.origin.point
            && self.blocked_next == other.blocked_next
            && self.assets.assets == other.assets.assets
            && self.assets.current()
            && other.assets.current()
    }
}

/// A bypass keeps the original destination. A local connector can end in a
/// checked partial prefix; `PlannedRoute::requires_replan_at_end` distinguishes
/// it from arrival.
pub struct CheckedLocalBypass {
    pub plan: PlannedRoute,
    pub via: Option<Vec3>,
}

/// The first positively checked step before a later confirmed obstruction on
/// the installed cursor. The actual step is checked again before dispatch.
pub struct RollingGroundContinuation {
    scope: Weak<Mutex<Option<RouteCursor>>>,
    request: GroundStaticJoinRequest,
    revision: u64,
    next: Vec3,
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
type StaticJoinPrefixProof = (Vec<(WorldPosition, Vec3)>, WorldPosition, bool, usize);

/// Same-probe support evidence for one exact Clear step.
#[derive(Clone, Debug, PartialEq)]
struct ExactGroundStepSupport {
    probes: Vec<[f32; 3]>,
    surfaces: Vec<RouteSurface>,
}
type ExactGroundSupportChain = Vec<Option<ExactGroundStepSupport>>;

#[derive(Default)]
struct StaticJoinCapture<'a> {
    diagnostic: Option<&'a mut GroundHorizonDiagnostic>,
    support: Option<&'a mut ExactGroundSupportChain>,
    assets: Option<&'a mut Vec<VisionAssetEvidence>>,
}

const STATIC_JOIN_PREFERRED_STEPS: usize = 36;
// Optional comparison starts at the first mandatory proof.

struct StaticJoinProofLimits<'a> {
    allow_connector_end: bool,
    require_clear: bool,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConnectorEndPolicy {
    LegacyRange,
    CheckedTerminal,
    CheckedEndpoint,
}

impl ConnectorEndPolicy {
    fn exact_terminal(self) -> bool {
        self != Self::LegacyRange
    }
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
    replan_at_end: bool,
    connector_prefix_len: usize,
    connector_end_policy: ConnectorEndPolicy,
    checked_install_proof: Option<CheckedHorizonInstallProof>,
}

impl RouteCursor {
    fn new(plan: PlannedRoute, current: Vec3, revision: u64) -> Self {
        let index = usize::from(plan.points.len() > 1);
        Self {
            revision,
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
            replan_at_end: plan.replan_at_end,
            connector_prefix_len: plan.connector_prefix_len,
            connector_end_policy: ConnectorEndPolicy::LegacyRange,
            checked_install_proof: None,
            index,
        }
    }
    // A legal leg can still fold across the incoming path. Reject that
    // branch before it claims a search cell, using the execution cursor's
    // own ambiguity and floor checks on the exact checked endpoints.
    fn tracks_connector(plan: &PlannedRoute) -> bool {
        let mut cursor = Self::new(plan.clone(), plan.points[0], 0);
        for (index, &point) in plan.points.iter().enumerate().skip(1) {
            cursor.index = index;
            cursor.last_position = point;
            if cursor
                .project_arc(WorldPosition {
                    map: plan.map,
                    point,
                    orientation: 0.,
                })
                .is_none()
            {
                return false;
            }
        }
        true
    }

    fn at_connector_terminal(&self, current: WorldPosition, destination: Vec3) -> Option<Vec3> {
        (self.replan_at_end
            && self.destination == destination
            && self.matches(current, destination)
            && self.index + 1 == self.points.len())
        .then(|| self.points.last().copied())
        .flatten()
    }

    fn connector_end_reached(&self, current: WorldPosition, destination: Vec3) -> bool {
        self.at_connector_terminal(current, destination)
            .is_some_and(|end| match self.connector_end_policy {
                ConnectorEndPolicy::LegacyRange => {
                    current.point.distance(end) <= LOCAL_CONNECTOR_END_RANGE
                }
                ConnectorEndPolicy::CheckedTerminal | ConnectorEndPolicy::CheckedEndpoint => {
                    checked_horizon_contact_matches(current.point, end)
                }
            })
    }

    /// Surface identity is a precision trigger only; normal execution must
    /// still prove the actual ground and static clearance of every step.
    fn exact_intermediate_contact_required(&self) -> bool {
        self.connector_end_policy == ConnectorEndPolicy::CheckedEndpoint
            && self.connector_prefix_len == self.points.len()
            && self.index > 0
            && self.index + 1 < self.points.len()
            && self
                .surfaces
                .get(self.index)
                .copied()
                .flatten()
                .zip(self.surfaces.get(self.index + 1).copied().flatten())
                .is_some_and(|(from, to)| {
                    from.kind == crate::detour::SurfaceKind::Ground
                        && to.kind == crate::detour::SurfaceKind::Ground
                        && from.identity != to.identity
                })
    }

    fn advance_checked_contact_index(&mut self, current: Vec3) {
        while self.index + 1 < self.points.len() && self.index < self.connector_prefix_len {
            let point = self.points[self.index];
            let reached = if self.exact_intermediate_contact_required() {
                checked_horizon_contact_matches(current, point)
            } else {
                checked_ground_waypoint_reached(current, point)
            };
            if !reached {
                break;
            }
            self.index += 1;
        }
    }

    fn near_exact_intermediate_contact(&self, current: Vec3) -> Option<Vec3> {
        let contact = *self.points.get(self.index)?;
        (self.exact_intermediate_contact_required()
            && checked_ground_waypoint_reached(current, contact)
            && !checked_horizon_contact_matches(current, contact))
        .then_some(contact)
    }

    fn intermediate_forward_gap(&self, current: Vec3, contact: Vec3) -> bool {
        (contact.x - current.x).hypot(contact.y - current.y) >= ROUTED_WAYPOINT_CONTACT_EPSILON
            && Self::contact_ahead(self.points[self.index - 1], current, contact)
    }

    fn contact_ahead(prior: Vec3, current: Vec3, end: Vec3) -> bool {
        let (dx, dy) = (end.x - prior.x, end.y - prior.y);
        dx.hypot(dy) >= 0.001 && dx * (end.x - current.x) + dy * (end.y - current.y) > 0.
    }

    fn checked_endpoint_forward_gap(&self, current: Vec3, end: Vec3) -> bool {
        self.points
            .get(self.points.len().saturating_sub(2))
            .is_some_and(|prior| Self::contact_ahead(*prior, current, end))
    }

    fn stranded_contact(&self, pose: WorldPosition, destination: Vec3, contact: Vec3) -> bool {
        let p = pose.point;
        (contact.x - p.x).hypot(contact.y - p.y) < ROUTED_WAYPOINT_CONTACT_EPSILON
            && Self::contact_ahead(self.points[self.index - 1], p, contact)
            && (self.near_exact_intermediate_contact(p) == Some(contact)
                || (self.at_connector_terminal(pose, destination) == Some(contact)
                    && !checked_horizon_contact_matches(p, contact)
                    && p.distance(contact) <= LOCAL_CONNECTOR_END_RANGE))
    }

    fn checked_endpoint_residual(&self, current: WorldPosition, destination: Vec3) -> Option<Vec3> {
        let end = self.at_connector_terminal(current, destination)?;
        (self.connector_end_policy.exact_terminal()
            && !checked_horizon_contact_matches(current.point, end)
            && current.point.distance(end) <= LOCAL_CONNECTOR_END_RANGE
            && (current.point.x - end.x).hypot(current.point.y - end.y)
                >= ROUTED_WAYPOINT_CONTACT_EPSILON
            && self.checked_endpoint_forward_gap(current.point, end))
        .then_some(end)
    }

    fn checked_endpoint_contact_mismatch(&self, current: WorldPosition, destination: Vec3) -> bool {
        self.connector_end_policy.exact_terminal()
            && self
                .at_connector_terminal(current, destination)
                .is_some_and(|end| {
                    !checked_horizon_contact_matches(current.point, end)
                        && ((current.point.x - end.x).hypot(current.point.y - end.y)
                            < ROUTED_WAYPOINT_CONTACT_EPSILON
                            || !self.checked_endpoint_forward_gap(current.point, end))
                })
    }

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
/// Equality is the complete execution identity (including floor assets,
/// surface order, connector corners and semantic end mode).
#[derive(Clone, Debug)]
pub struct PlannedRoute {
    map: u32,
    destination: Vec3,
    points: Vec<Vec3>,
    surfaces: Vec<Option<RouteSurface>>,
    // An explicitly partial connector is not an arrival at destination.
    replan_at_end: bool,
    // A generated partial connector hands off its independently checked
    // endpoint to a new route, not a nearby approximate contact.
    exact_connector_terminal: bool,
    // Retain the checked execution corners rather than applying the ordinary
    // near-waypoint shortcut to the connector's collision proof.
    connector_prefix_len: usize,
    // Advisory original generation (not the checked segment or cursor).
    corridor: Option<Arc<[crate::detour::DirectedCorridor]>>,
    independent_legs: Option<Arc<[crate::detour::DirectedCorridor]>>,
    // Only edges shared with the original blocked graph can restore it.
    // Never expose this through directed_corridor() or candidate scoring.
    pending_suffix: Option<Arc<PendingSuffix>>,
}

#[derive(Debug)]
struct PendingSuffix {
    graph: Arc<[crate::detour::DirectedCorridor]>,
    first: usize,
}

impl PendingSuffix {
    fn shared(
        graph: &Arc<[crate::detour::DirectedCorridor]>,
        rest: &[crate::detour::DirectedCorridor],
    ) -> Option<Arc<Self>> {
        let ([original], [continuation]) = (graph.as_ref(), rest) else {
            return None;
        };
        if original.map != continuation.map
            || original.requested_goal != continuation.requested_goal
            || original.goal != continuation.goal
            || !original.assets_current()
            || !continuation.assets_current()
        {
            return None;
        }
        // Different origins can change the samples and costs. Compare the
        // actual directed surfaces and finite boundaries back from the goal.
        let count = original
            .edges
            .iter()
            .rev()
            .zip(continuation.edges.iter().rev())
            .take_while(|(a, b)| a.from == b.from && a.to == b.to && a.boundary == b.boundary)
            .count();
        let first = original.edges.len() - count;
        original.edges[first..]
            .iter()
            .any(|e| e.boundary.is_some())
            .then(|| {
                Arc::new(Self {
                    graph: graph.clone(),
                    first,
                })
            })
    }
}

impl PartialEq for PlannedRoute {
    fn eq(&self, other: &Self) -> bool {
        self.map == other.map
            && self.destination == other.destination
            && self.points == other.points
            && self.surfaces == other.surfaces
            && self.replan_at_end == other.replan_at_end
            && self.exact_connector_terminal == other.exact_connector_terminal
            && self.connector_prefix_len == other.connector_prefix_len
    }
}

/// Rank only lateral displacement of an already strictly checked contact
/// that recedes from the same physical obstruction. Symmetric under reflection.
fn necessary_retreat_lateral_score(
    origin: Vec3,
    incoming: f32,
    blocker: Vec3,
    next: Vec3,
) -> Option<f32> {
    let dx = next.x - origin.x;
    let dy = next.y - origin.y;
    let (sin, cos) = incoming.sin_cos();
    let lateral = (cos * dy - sin * dx).abs();
    (lateral.is_finite() && dx * (blocker.x - origin.x) + dy * (blocker.y - origin.y) < 0.)
        .then_some(lateral)
}

/// Admission supplies a separate strict continuation; the caller owns
/// actual history, risk, and action authority.
pub type GroundDepartureAdmission<'a> =
    dyn Fn(&CheckedGroundHorizon, &(dyn Fn() -> bool + Sync)) -> Option<CheckedGroundHorizon> + 'a;

/// Positive executable ground segment plus an advisory unvalidated tail.
/// The tail starts at the exact proof endpoint, never at a projected future
/// actor pose accepted as actual movement.
#[derive(Clone, Debug)]
pub struct CheckedGroundHorizon {
    generation: Arc<()>,
    /// Advisory only. The engine must rebase and revalidate at each seam.
    pub prepared: Option<Box<Self>>,
    pub segment: PlannedRoute,
    pub endpoint: WorldPosition,
    pub continuation_hint: Option<PlannedRoute>,
    pub full_hint_cost: f32,
    // Exact static assets used by the executable proof, not its raw tail.
    assets: VisionAssetEvidence,
    // Original proof scope and optional observed exact rejected continuation.
    // Neither grants authority to a future pose.
    observation: Box<GroundProofObservation>,
}

/// Immutable proof token for the exact currently installed checked strip.
#[derive(Clone, Debug)]
pub struct CheckedHorizonInstallProof {
    request: GroundStaticJoinRequest,
    segment_identity: u64,
    assets: Arc<VisionAssetEvidence>,
}
/// Captured current cursor and last strict actual endpoint. Advisory only.
#[derive(Clone, Debug)]
pub struct GroundCursorStitch {
    route: RouteCursor,
    current: WorldPosition,
    origin_surface: RouteSurface,
    index: usize,
    remaining_after_contact: f32,
}
/// Strict projected stitch, with the actual incoming proof token retained.
#[derive(Clone, Debug)]
pub struct GroundCursorStitchProof {
    points: Vec<Vec3>,
    assets: Arc<VisionAssetEvidence>,
    revision: u64,
}
impl GroundCursorStitchProof {
    pub fn points(&self) -> &[Vec3] {
        &self.points
    }
    pub fn assets_current(&self) -> bool {
        self.assets.current()
    }
}
#[derive(Clone, Debug)]
struct DirectedStitchAdmission {
    assets: Arc<VisionAssetEvidence>,
    revision: u64,
    speed: f32,
}
impl GroundCursorStitch {
    /// Conservative known arc; excludes the as-yet-unproved current stitch.
    pub fn remaining_after_contact(&self) -> f32 {
        self.remaining_after_contact
    }
}
impl CheckedGroundHorizon {
    pub fn localized_body_avoidance_request(
        &self,
        context: GroundPreviewContext,
        actual: WorldPosition,
    ) -> Option<GroundStaticJoinRequest> {
        let admission = self.observation.body_avoidance.as_ref()?;
        if !admission.request.context.matches(context)
            || admission.request.current.map != actual.map
            || !admission.assets.current()
        {
            return None;
        }
        Some(GroundStaticJoinRequest {
            context,
            current: actual,
            ..admission.request
        })
    }
    pub fn localized_body_avoidance_summary(&self) -> Option<serde_json::Value> {
        let p = self.observation.body_avoidance.as_ref()?;
        let mut last = self;
        while let Some(next) = last.prepared.as_deref() {
            last = next;
        }
        Some(
            serde_json::json!({"candidate_endpoint":last.endpoint.point,"graph_leg":p.graph_index,"occurrence":p.occurrence,"crossing":p.crossing,"actor_crossing_evidence":false,"later_directed_suffix_rejoin":false}),
        )
    }
    pub fn has_localized_body_avoidance(&self) -> bool {
        self.observation.body_avoidance.is_some()
    }
    pub fn checked_install_proof(&self) -> Option<CheckedHorizonInstallProof> {
        Some(CheckedHorizonInstallProof {
            request: self.observation.request,
            segment_identity: self.segment.rejection_identity()["identity"].as_u64()?,
            assets: Arc::new(self.assets.clone()),
        })
    }
}

#[derive(Clone, Debug)]
struct GroundProofObservation {
    request: GroundStaticJoinRequest,
    negative: Option<Box<GroundKnownNegative>>,
    supported_prefix_blocker: Option<Box<SupportedPrefixBlocker>>,
    directed_support: Option<Arc<[Option<ExactGroundStepSupport>]>>,
    directed_admission: Option<Box<DirectedRejoinAdmission>>,
    body_avoidance: Option<Box<LocalizedBodyAvoidanceAdmission>>,
}

/// Projected strict rejoin evidence only; no actor receipt.
#[derive(Clone, Debug, PartialEq)]
pub struct DirectedSuffixJoinProof {
    incumbent_terminal_occurrence: usize,
    incumbent_rejoin_occurrence: usize,
    candidate_rejoin_occurrence: usize,
    common_suffix_edges: usize,
    edge: crate::detour::DirectedCorridorEdge,
    crossing: [Vec3; 2],
    strip: usize,
    step: usize,
    independent_successor_strips: usize,
    onward_occurrence: usize,
    onward_endpoint: Vec3,
    remaining_graph_cost: f32,
}
impl DirectedSuffixJoinProof {
    pub fn summary(&self) -> serde_json::Value {
        serde_json::json!({"incumbent_terminal_occurrence":self.incumbent_terminal_occurrence,
            "incumbent_rejoin_occurrence":self.incumbent_rejoin_occurrence,"candidate_rejoin_occurrence":self.candidate_rejoin_occurrence,
            "common_suffix_edges":self.common_suffix_edges,"edge":self.edge,"projected_strict_crossing":self.crossing,
            "strict_strip":self.strip,"strict_step":self.step,"independent_successor_strips":self.independent_successor_strips,
            "same_suffix_onward_occurrence":self.onward_occurrence,"same_suffix_onward_endpoint":self.onward_endpoint,
            "same_remaining_graph_cost_advisory":self.remaining_graph_cost,"actor_receipt":false,"movement_authority":false})
    }
}
#[derive(Clone, Debug)]
struct DirectedRejoinAdmission {
    incumbent: Box<CheckedGroundHorizon>,
    relation: DirectedSuffixJoinProof,
    stitch: Option<DirectedStitchAdmission>,
}

/// A concrete observed rejection of one checked chord, not a claim that a
/// whole route is blocked. These observations never grant movement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GroundKnownNegativeKind {
    StaticBlocked,
    SeparationOnly,
    LoadedSupportHole,
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct GroundKnownNegativeKey {
    pub kind: GroundKnownNegativeKind,
    pub from: WorldPosition,
    pub to: Vec3,
}

#[derive(Clone, Debug)]
struct GroundKnownNegative {
    request: GroundStaticJoinRequest,
    key: GroundKnownNegativeKey,
    assets: VisionAssetEvidence,
    hole_support: Option<[RouteSurface; 2]>,
}

/// Captured exact static separation rejection. This token is advisory only:
/// it cannot authorize a recovery step or establish current clearance.
#[derive(Clone, Debug, PartialEq)]
pub struct SeparationEpisodeBlocker {
    request: GroundStaticJoinRequest,
    key: GroundKnownNegativeKey,
    assets: std::sync::Arc<VisionAssetEvidence>,
}

impl SeparationEpisodeBlocker {
    pub fn current(
        &self,
        context: GroundPreviewContext,
        origin: WorldPosition,
        goal: Vec3,
        range: f32,
    ) -> bool {
        self.request.context.matches(context)
            && self.key.from == origin
            && self.request.destination == goal
            && self.request.acceptable_range == range
            && self.assets.current()
    }

    pub fn key(&self) -> GroundKnownNegativeKey {
        self.key
    }
}

/// Current proof of a static body collision on an exact supported prefix
/// of a separately rejected, incomplete-support chord. This is advisory:
/// the original ground-support failure remains unchanged, and this is not
/// the ordinary full-chord `GroundKnownNegative` or movement permission.
#[derive(Clone, Debug, PartialEq)]
pub struct SupportedPrefixBlocker {
    request: GroundStaticJoinRequest,
    from: WorldPosition,
    attempted_to: Vec3,
    prefix_to: Vec3,
    full_probes: Vec<[f32; 3]>,
    full_tiles: Vec<[i32; 3]>,
    support: Vec<RouteSurface>,
    floors: Vec<f32>,
    assets: VisionAssetEvidence,
}

impl SupportedPrefixBlocker {
    fn matches(&self, request: GroundStaticJoinRequest, terminal: WorldPosition) -> bool {
        same_ground_candidate_request(self.request, request)
            && self.from == terminal
            && self.assets.current()
    }

    pub fn from(&self) -> WorldPosition {
        self.from
    }
    pub fn prefix_to(&self) -> Vec3 {
        self.prefix_to
    }
    pub fn attempted_to(&self) -> Vec3 {
        self.attempted_to
    }

    pub fn summary(&self) -> serde_json::Value {
        serde_json::json!({"from":self.from,"attempted_to":self.attempted_to,
            "supported_prefix_to":self.prefix_to,"full_probes":self.full_probes,"full_tiles":self.full_tiles,
            "named_support":self.support,
            "verified_floor_heights":self.floors,"body_clearance":"blocked",
            "full_chord":"ground_support_rejected","asset_basis":"captured_prefix_proof",
            "movement_authority":false})
    }
}

impl serde::Serialize for SupportedPrefixBlocker {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde::Serialize::serialize(&self.summary(), serializer)
    }
}

// Existing finite interval order, shared by both localized body and
// ordinary separation contact proposals.
const PORTAL_CONTACT_FRACTIONS: [f32; 5] = [0.5, 0.25, 0.75, 0.125, 0.875];

/// Current original graph departure for a localized supported-body detour.
/// Graph/portal identity guides candidate generation; it is not actor proof.
#[derive(Clone, Debug)]
pub struct BodyAvoidanceGuide {
    request: GroundStaticJoinRequest,
    blocker: SupportedPrefixBlocker,
    owner: RouteSurface,
    corridor: Arc<[crate::detour::DirectedCorridor]>,
    graph_index: usize,
    occurrence: usize,
    contacts: Vec<[WorldPosition; 2]>,
    next_contact: WorldPosition,
}
impl BodyAvoidanceGuide {
    pub fn origin(&self) -> WorldPosition {
        self.blocker.from
    }
    pub fn portal_contacts(&self) -> &[[WorldPosition; 2]] {
        &self.contacts
    }
    pub fn onward_contact(&self) -> WorldPosition {
        self.next_contact
    }
    pub fn owner(&self) -> RouteSurface {
        self.owner
    }
    pub fn blocker_direction(&self) -> Vec3 {
        self.blocker.prefix_to
    }
    pub fn occurrence(&self) -> usize {
        self.occurrence
    }
    pub fn graph_index(&self) -> usize {
        self.graph_index
    }
    fn graph(&self) -> Option<&crate::detour::DirectedCorridor> {
        self.corridor.get(self.graph_index)
    }
    fn assets_current(&self) -> bool {
        self.blocker.assets.current() && self.graph().is_some_and(|g| g.assets_current())
    }
}

/// Positive normal local contact, with exact same-sweep support and assets.
/// Only the normal checked horizon and actual lane may admit execution.
#[derive(Clone, Debug)]
pub struct BodyAvoidanceContact {
    from: WorldPosition,
    pub endpoint: WorldPosition,
    first: RouteSurface,
    pub surface: RouteSurface,
    assets: VisionAssetEvidence,
    pub crossed: Option<usize>,
}
impl BodyAvoidanceContact {
    pub fn assets(&self) -> &VisionAssetEvidence {
        &self.assets
    }
}

#[derive(Clone, Debug)]
pub struct BodyAvoidanceStrip {
    pub horizon: CheckedGroundHorizon,
    assets: VisionAssetEvidence,
    occurrence: usize,
    graph_index: usize,
    crossing: [Vec3; 2],
}
impl BodyAvoidanceStrip {
    /// Exact local-strip and finite-crossing assets, for proof scheduling only.
    pub fn assets(&self) -> &VisionAssetEvidence {
        &self.assets
    }
}

/// Localized proof of a different physical contact on the same finite
/// outgoing portal. Not a later graph occurrence or actor crossing.
#[derive(Clone, Debug)]
struct LocalizedBodyAvoidanceAdmission {
    request: GroundStaticJoinRequest,
    assets: VisionAssetEvidence,
    graph_index: usize,
    occurrence: usize,
    crossing: [Vec3; 2],
    stitch: Option<DirectedStitchAdmission>,
}

impl GroundKnownNegative {
    fn matches(&self, request: GroundStaticJoinRequest, endpoint: WorldPosition) -> bool {
        same_ground_candidate_request(self.request, request)
            && self.key.from.map == endpoint.map
            && self.key.from.point == endpoint.point
            && !self.assets.assets.is_empty()
    }
}

fn same_ground_candidate_request(a: GroundStaticJoinRequest, b: GroundStaticJoinRequest) -> bool {
    a.context.matches(b.context)
        && a.current.map == b.current.map
        && a.destination == b.destination
        && a.maximum_step.is_finite()
        && b.maximum_step.is_finite()
        && a.maximum_step > 0.
        && b.maximum_step > 0.
        && a.maximum_step.min(0.7) == b.maximum_step.min(0.7)
        && a.acceptable_range == b.acceptable_range
        && a.use_3d_arrival == b.use_3d_arrival
}

/// Why already-produced checked evidence stops. An unexamined raw hint,
/// legacy readiness rejection or missing geometry is Unknown, not a blocker.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GroundContinuationUnknown {
    NotExamined,
    ScopeMismatch,
    Incomplete,
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GroundObservedContinuation {
    Arrived,
    PositiveTail,
    KnownNegative(GroundKnownNegativeKey),
    Unknown(GroundContinuationUnknown),
    Cancelled,
}

/// An asset token is captured by the original proof, not queried again by
/// the shadow comparator. Actual adoption must revalidate the token.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GroundCandidateAssetObservation {
    NotCaptured,
    CapturedAtProofNotRevalidated,
}

/// Pure observation over already checked segments. No extra route, geometry,
/// file or asset query is performed and no executable authority is added.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct GroundCandidateObservation {
    pub checked_strips: usize,
    pub endpoint: Option<WorldPosition>,
    pub continuation: GroundObservedContinuation,
    pub asset_current_at_comparison: GroundCandidateAssetObservation,
}

impl GroundCandidateObservation {
    pub fn from_checked(
        request: GroundStaticJoinRequest,
        first: Option<&CheckedGroundHorizon>,
        diagnostic: Option<&GroundHorizonDiagnostic>,
        cancelled: bool,
    ) -> Self {
        let mut observation = Self {
            checked_strips: 0,
            endpoint: None,
            asset_current_at_comparison: GroundCandidateAssetObservation::NotCaptured,
            continuation: GroundObservedContinuation::Unknown(
                GroundContinuationUnknown::NotExamined,
            ),
        };
        if cancelled || diagnostic.is_some_and(|d| matches!(d.stage, GroundHorizonStage::Cancelled))
        {
            observation.continuation = GroundObservedContinuation::Cancelled;
            return observation;
        }
        let Some(mut leg) = first else {
            if let Some(negative) = diagnostic
                .and_then(|d| d.observed_negative.as_ref())
                .filter(|negative| negative.matches(request, request.current))
            {
                observation.continuation = GroundObservedContinuation::KnownNegative(negative.key);
                observation.asset_current_at_comparison =
                    GroundCandidateAssetObservation::CapturedAtProofNotRevalidated;
            } else if diagnostic.is_some() {
                observation.continuation =
                    GroundObservedContinuation::Unknown(GroundContinuationUnknown::Incomplete);
            }
            return observation;
        };
        let mut here = request.current;
        for _ in 0..4 {
            if !same_ground_candidate_request(leg.observation.request, request)
                || leg.observation.request.current.point != here.point
                || leg.segment.points.first() != Some(&here.point)
                || leg.segment.points.last() != Some(&leg.endpoint.point)
                || leg.segment.map != here.map
                || leg.endpoint.map != here.map
                || !leg.segment.targets(request.destination)
                || leg.segment.points.len() < 2
                || leg.assets.assets.is_empty()
            {
                observation.continuation =
                    GroundObservedContinuation::Unknown(GroundContinuationUnknown::ScopeMismatch);
                return observation;
            }
            observation.checked_strips += 1;
            observation.asset_current_at_comparison =
                GroundCandidateAssetObservation::CapturedAtProofNotRevalidated;
            observation.endpoint = Some(leg.endpoint);
            here = leg.endpoint;
            let distance = if request.use_3d_arrival {
                here.point.distance(request.destination)
            } else {
                (here.point.x - request.destination.x).hypot(here.point.y - request.destination.y)
            };
            if !leg.segment.requires_replan_at_end() && distance <= request.acceptable_range {
                observation.continuation = GroundObservedContinuation::Arrived;
                return observation;
            }
            if let Some(next) = leg.prepared.as_deref() {
                // An independently checked successor can supersede the old
                // raw continuation's observed rejection at this same seam.
                leg = next;
                continue;
            }
            if let Some(negative) = leg
                .observation
                .negative
                .as_ref()
                .filter(|negative| negative.matches(request, here))
            {
                observation.continuation = GroundObservedContinuation::KnownNegative(negative.key);
                return observation;
            }
            break;
        }
        if observation.checked_strips > 1 {
            observation.continuation = GroundObservedContinuation::PositiveTail;
        }
        observation
    }
}

/// Advisory actual occurrence tracking for one original exact graph leg.
/// It has no effect on movement permissions, route cursor or arrival.
#[derive(Clone, Debug)]
pub struct DirectedCorridorTrack {
    corridor: Arc<[crate::detour::DirectedCorridor]>,
    assets: VisionAssetEvidence,
    request: GroundStaticJoinRequest,
    occurrence: usize,
    leg_index: usize,
    seeded: bool,
    awaiting_suffix: bool,
    suffix: Option<Arc<PendingSuffix>>,
}

#[derive(Clone, Copy, Debug)]
pub struct DirectedCorridorCrossing {
    occurrence: usize,
    leg_index: usize,
    join: bool,
    route_revision: u64,
    cursor_index: usize,
    from: WorldPosition,
    to: WorldPosition,
    supports: [RouteSurface; 2],
}

#[derive(Clone, Copy, Debug)]
pub enum DirectedCorridorStep {
    Within,
    Crossing(DirectedCorridorCrossing),
}

impl DirectedCorridorTrack {
    fn leg(&self) -> &crate::detour::DirectedCorridor {
        &self.corridor[self.leg_index]
    }
    pub fn from_horizon(horizon: &CheckedGroundHorizon) -> Option<Self> {
        let segment = &horizon.segment;
        let awaiting_suffix = segment.corridor.is_none() && segment.pending_suffix.is_some();
        let corridor = segment
            .corridor
            .as_ref()
            .or(segment.independent_legs.as_ref())
            .or_else(|| segment.pending_suffix.as_ref().map(|s| &s.graph))?
            .clone();
        let request = horizon.observation.request;
        if corridor.is_empty()
            || corridor.iter().any(|leg| leg.map != request.current.map)
            || corridor.last()?.requested_goal != request.destination
            || (awaiting_suffix && corridor.len() != 1)
        {
            return None;
        }
        Some(Self {
            corridor,
            assets: horizon.assets.clone(),
            request,
            occurrence: 0,
            leg_index: 0,
            seeded: false,
            awaiting_suffix,
            suffix: segment.pending_suffix.clone(),
        })
    }
    pub fn rebind(&mut self, next: &Self) -> bool {
        // A newly negotiated connector must earn its own receipt even
        // when both attempts kept the same original graph.
        if next.suffix.as_ref().is_some_and(|next| {
            self.suffix
                .as_ref()
                .is_none_or(|old| !Arc::ptr_eq(old, next))
        }) || (self.awaiting_suffix && next.suffix.is_none())
        {
            return false;
        }
        if Arc::ptr_eq(&self.corridor, &next.corridor)
            && same_ground_candidate_request(self.request, next.request)
            && next.assets.current()
            && next.corridor.iter().all(|leg| leg.assets_current())
        {
            self.assets = next.assets.clone();
            true
        } else {
            false
        }
    }
    pub fn matches(&self, context: GroundPreviewContext, map: u32, goal: Vec3, range: f32) -> bool {
        self.request.context.matches(context)
            && self.request.current.map == map
            && self.request.destination == goal
            && self.request.acceptable_range == range
    }
    /// Restore only the identical retained graph after an actual portal receipt.
    /// The worker still has to prepare and validate the physical continuation.
    pub fn restore_received_suffix(
        &self,
        hint: &mut PlannedRoute,
        request: GroundStaticJoinRequest,
    ) -> bool {
        if self.corridor.len() != 1
            || self.observed_occurrence().is_none_or(|index| index == 0)
            || !same_ground_candidate_request(self.request, request)
            || hint.map != request.current.map
            || hint.destination != request.destination
            || hint.points.first() != Some(&request.current.point)
            || hint.corridor.is_some()
            || !hint.pending_suffix.as_ref().is_some_and(|suffix| {
                self.suffix
                    .as_ref()
                    .is_some_and(|old| Arc::ptr_eq(old, suffix))
                    && self.occurrence > suffix.first
            })
            || !self.current_assets()
        {
            return false;
        }
        hint.corridor = hint.pending_suffix.take().map(|s| s.graph.clone());
        true
    }
    pub fn observed_occurrence(&self) -> Option<usize> {
        (self.seeded && !self.awaiting_suffix).then(|| {
            self.corridor[..self.leg_index]
                .iter()
                .map(|leg| leg.edges.len() + 1)
                .sum::<usize>()
                + self.occurrence
        })
    }
    pub fn summary(&self) -> serde_json::Value {
        if self.awaiting_suffix {
            return serde_json::json!({"occurrence":null, "awaiting_suffix":true,"arrival_authority":false});
        }
        serde_json::json!({"seeded_at_actual_origin":self.seeded,"occurrence":self.observed_occurrence(),
            "leg_index":self.leg_index,"leg_count":self.corridor.len(),"corridor":self.leg().occurrence_summary(self.occurrence),"arrival_authority":false})
    }
    fn current_assets(&self) -> bool {
        self.assets.current() && self.corridor.iter().all(|leg| leg.assets_current())
    }
    fn current_surface(&self) -> &crate::detour::DirectedCorridorSurface {
        self.leg()
            .edges
            .get(self.occurrence)
            .map(|edge| &edge.from)
            .unwrap_or(&self.leg().goal)
    }
    /// Observe the current actual strict step only. No replan/stop permission
    /// and no receipt or occurrence progress is granted at dispatch.
    pub fn checked_step(
        &mut self,
        controller: &MovementController,
        revision: u64,
        from: WorldPosition,
        to: WorldPosition,
    ) -> Option<DirectedCorridorStep> {
        if from.map != self.leg().map
            || from.map != to.map
            || !controller.strictly_clear_ground_step(from, to.point)
        {
            return None;
        }
        let (cursor_index, owned_start) = {
            let route = lock_recover(&controller.route);
            let route = route.as_ref()?;
            if route.revision != revision
                || route.map != from.map
                || route.destination != self.request.destination
                || route.connector_end_policy != ConnectorEndPolicy::CheckedEndpoint
                || route.connector_prefix_len != route.points.len()
            {
                return None;
            }
            route.points.get(route.index)?;
            (
                route.index,
                route
                    .surfaces
                    .get(route.index.checked_sub(1)?)
                    .copied()
                    .flatten()?,
            )
        };
        let supports = {
            let geometry = lock_recover(&controller.geometry);
            let sample = geometry.as_ref()?.sample.as_ref()?;
            sample
                .exact_surfaces
                .iter()
                .copied()
                .collect::<Option<Vec<_>>>()?
        };
        let a = *supports.first()?;
        let b = *supports.last()?;
        let navigation = controller.navigation.as_ref()?;
        // Local travel can reach any part of this exact generated suffix.
        // Match a unique directed transition, never a nearby polygon. Do
        // not move the receipt cursor until the actual crossing is accepted.
        let occurrence =
            if self.awaiting_suffix {
                if !self.current_assets() {
                    return None;
                }
                let mut matches =
                    self.leg().edges.iter().enumerate().filter(|(_, edge)| {
                        edge.from.matches_checked(a) && edge.to.matches_checked(b)
                    });
                let Some((index, _)) = matches.next() else {
                    return Some(DirectedCorridorStep::Within);
                };
                if index < self.suffix.as_ref()?.first {
                    return Some(DirectedCorridorStep::Within);
                }
                if matches.next().is_some() || !owned_start.same_ground_identity(a) {
                    return None;
                }
                index
            } else {
                if !self.current_surface().matches_checked(a) {
                    return None;
                }
                if !self.seeded {
                    // A freshly generated graph starts only at its actual request
                    // origin, never at a projected future seam or nearest polygon.
                    if self.occurrence != 0
                        || from.point != self.leg().requested_origin
                        || !self.current_assets()
                        || !owned_start.same_ground_identity(a)
                        || !navigation.exact_ground_support_current(
                            from.map,
                            &[[from.point.x, from.point.y, from.point.z]],
                            &[a],
                            &|| false,
                        )
                    {
                        return None;
                    }
                    self.seeded = true;
                }
                if self.current_surface().matches_checked(b) {
                    if self.occurrence == self.leg().edges.len()
                        && let Some(next) = self.corridor.get(self.leg_index + 1)
                        && self.leg().goal == next.start
                        && (self.leg().projected_goal == next.projected_origin
                            || from.point == self.leg().projected_goal)
                        && to.point == next.projected_origin
                        && supports
                            .iter()
                            .all(|p| self.current_surface().matches_checked(*p))
                        && self.current_assets()
                        && navigation.exact_ground_support_current(
                            from.map,
                            &[
                                [from.point.x, from.point.y, from.point.z],
                                [to.point.x, to.point.y, to.point.z],
                            ],
                            &[a, b],
                            &|| false,
                        )
                    {
                        return Some(DirectedCorridorStep::Crossing(DirectedCorridorCrossing {
                            occurrence: self.occurrence,
                            leg_index: self.leg_index,
                            join: true,
                            route_revision: revision,
                            cursor_index,
                            from,
                            to,
                            supports: [a, b],
                        }));
                    }
                    return supports
                        .iter()
                        .all(|p| self.current_surface().matches_checked(*p))
                        .then_some(DirectedCorridorStep::Within);
                }
                self.occurrence
            };
        let edge = self.leg().edges.get(occurrence)?;
        let boundary = edge.boundary?;

        // Projected installed metadata can name the adjacent overlapping
        // polygon; it is not actual support evidence. The owned exact
        // installed cursor and latest actual strict sampled support chain
        // remain binding; independent current own support is required below.
        let mut entered = false;
        if !edge.from.matches_checked(a)
            || !edge.to.matches_checked(b)
            || !supports.iter().all(|p| {
                if edge.to.matches_checked(*p) {
                    entered = true;
                    true
                } else {
                    !entered && edge.from.matches_checked(*p)
                }
            })
        {
            return None;
        }
        let [p, q] = boundary;
        let side = |r: Vec3| (q.x - p.x) * (r.y - p.y) - (q.y - p.y) * (r.x - p.x);
        if (side(from.point) * side(to.point)).partial_cmp(&0.) != Some(std::cmp::Ordering::Less)
            || !crosses_exact_ground_portal(&[from, to], boundary)
            || !self.current_assets()
            || !navigation.exact_ground_support_current(
                from.map,
                &[
                    [from.point.x, from.point.y, from.point.z],
                    [to.point.x, to.point.y, to.point.z],
                ],
                &[a, b],
                &|| false,
            )
        {
            return None;
        }
        Some(DirectedCorridorStep::Crossing(DirectedCorridorCrossing {
            occurrence,
            leg_index: self.leg_index,
            join: false,
            route_revision: revision,
            cursor_index,
            from,
            to,
            supports: [a, b],
        }))
    }
    /// This only records an exact crossing after the engine has correlated
    /// its actual current transport and pose receipt. Never called for a
    /// forecast or from the raw graph.
    pub fn accept_crossing(
        &mut self,
        controller: &MovementController,
        crossing: DirectedCorridorCrossing,
        actual: WorldPosition,
    ) -> bool {
        if crossing.leg_index != self.leg_index
            || self
                .suffix
                .as_ref()
                .is_some_and(|suffix| crossing.occurrence < suffix.first)
            || (!self.awaiting_suffix && (!self.seeded || crossing.occurrence != self.occurrence))
            || actual.map != crossing.to.map
            || actual.point != crossing.to.point
            || !self.current_assets()
        {
            return false;
        }
        let owned = lock_recover(&controller.route)
            .as_ref()
            .is_some_and(|route| {
                route.revision == crossing.route_revision
                    && route.index == crossing.cursor_index
                    && route.map == actual.map
                    && route.destination == self.request.destination
                    && route.connector_end_policy == ConnectorEndPolicy::CheckedEndpoint
            });
        if !owned {
            return false;
        }
        if crossing.join {
            let Some(next) = self.corridor.get(self.leg_index + 1) else {
                return false;
            };
            if self.awaiting_suffix
                || !self.seeded
                || self.occurrence != self.leg().edges.len()
                || self.leg().goal != next.start
                || (self.leg().projected_goal != next.projected_origin
                    && crossing.from.point != self.leg().projected_goal)
                || actual.point != next.projected_origin
                || !crossing
                    .supports
                    .iter()
                    .all(|s| self.leg().goal.matches_checked(*s))
                || !controller.navigation.as_ref().is_some_and(|nav| {
                    nav.exact_ground_support_current(
                        actual.map,
                        &[
                            [
                                crossing.from.point.x,
                                crossing.from.point.y,
                                crossing.from.point.z,
                            ],
                            [actual.point.x, actual.point.y, actual.point.z],
                        ],
                        &crossing.supports,
                        &|| false,
                    )
                })
            {
                return false;
            }
            self.leg_index += 1;
            self.occurrence = 0;
            return true;
        }
        let Some(edge) = self.leg().edges.get(crossing.occurrence) else {
            return false;
        };
        if !edge.from.matches_checked(crossing.supports[0])
            || !edge.to.matches_checked(crossing.supports[1])
        {
            return false;
        }
        if !controller.navigation.as_ref().is_some_and(|navigation| {
            navigation.exact_ground_support_current(
                actual.map,
                &[
                    [
                        crossing.from.point.x,
                        crossing.from.point.y,
                        crossing.from.point.z,
                    ],
                    [actual.point.x, actual.point.y, actual.point.z],
                ],
                &crossing.supports,
                &|| false,
            )
        }) {
            return false;
        }
        self.awaiting_suffix = false;
        self.seeded = true;
        self.occurrence = crossing.occurrence + 1;
        if self.occurrence == self.leg().edges.len()
            && let Some(next) = self.corridor.get(self.leg_index + 1)
            && self.leg().goal == next.start
            && self.leg().projected_goal == next.projected_origin
            && actual.point == next.projected_origin
        {
            self.leg_index += 1;
            self.occurrence = 0;
        }
        true
    }
}

impl CheckedGroundHorizon {
    pub fn retain_zero_directed_obstruction(
        &mut self,
        request: GroundStaticJoinRequest,
        diagnostic: &GroundHorizonDiagnostic,
    ) -> bool {
        let Some(negative) = diagnostic.observed_negative.as_ref().filter(|negative| {
            (match negative.key.kind {
                GroundKnownNegativeKind::LoadedSupportHole => negative.hole_support.is_some(),
                GroundKnownNegativeKind::SeparationOnly => {
                    diagnostic.separation_episode_blocker().is_some() && negative.request == request
                }
                _ => false,
            }) && negative.key.from == self.endpoint
                && negative.matches(request, self.endpoint)
                && negative.assets.current()
        }) else {
            return false;
        };
        if diagnostic.checked_steps != 0
            || diagnostic.positive_arc_yards != 0.
            || !self.assets.current()
        {
            return false;
        }
        self.observation.negative = Some(negative.clone());
        true
    }

    /// Retain the separate supported-prefix obstruction only on the exact
    /// checked terminal whose next candidate had zero positive steps.
    pub fn retain_zero_supported_prefix_blocker(
        &mut self,
        request: GroundStaticJoinRequest,
        diagnostic: &GroundHorizonDiagnostic,
    ) -> bool {
        let Some(blocker) = diagnostic
            .supported_prefix_blocker
            .as_ref()
            .filter(|blocker| {
                blocker.matches(request, self.endpoint)
                    && request.current == self.endpoint
                    && same_ground_candidate_request(self.observation.request, request)
            })
        else {
            return false;
        };
        if diagnostic.checked_steps != 0
            || diagnostic.positive_arc_yards != 0.
            || !self.assets.current()
        {
            return false;
        }
        self.observation.supported_prefix_blocker = Some(blocker.clone());
        true
    }

    /// Historical advisory prefix blockage only. It is not part of the
    /// ordinary continuation classifier, and current consumers must recheck
    /// the exact original failed chord before using it.
    pub fn supported_prefix_blocker(
        &self,
        request: GroundStaticJoinRequest,
    ) -> Option<&SupportedPrefixBlocker> {
        if self.observation.request.current != request.current
            || !same_ground_candidate_request(self.observation.request, request)
        {
            return None;
        }
        let observation =
            GroundCandidateObservation::from_checked(request, Some(self), None, false);
        if observation.checked_strips == 0
            || observation.continuation
                == GroundObservedContinuation::Unknown(GroundContinuationUnknown::ScopeMismatch)
        {
            return None;
        }
        let mut terminal = self;
        for strip in 0..observation.checked_strips {
            if !terminal.captured_assets_current() {
                return None;
            }
            if strip + 1 < observation.checked_strips {
                terminal = terminal.prepared.as_deref()?;
                continue;
            }
            if terminal.prepared.is_some() {
                return None;
            }
            return terminal
                .observation
                .supported_prefix_blocker
                .as_deref()
                .filter(|b| b.matches(request, terminal.endpoint));
        }
        None
    }

    pub fn mark_directed_rejoin(
        &mut self,
        incumbent: CheckedGroundHorizon,
        relation: DirectedSuffixJoinProof,
    ) {
        self.observation.directed_admission = Some(Box::new(DirectedRejoinAdmission {
            incumbent: Box::new(incumbent),
            relation,
            stitch: None,
        }));
    }
    pub fn has_directed_rejoin(&self) -> bool {
        self.observation.directed_admission.is_some()
    }

    /// A changed incoming asset or speed rejects only that optional
    /// preference at the actual seam; it cannot erase the old incumbent.
    pub fn bind_directed_rejoin_stitch(&mut self, proof: &GroundCursorStitchProof, speed: f32) {
        let stitch = DirectedStitchAdmission {
            assets: proof.assets.clone(),
            revision: proof.revision,
            speed,
        };
        if let Some(marker) = self.observation.directed_admission.as_mut() {
            marker.stitch = Some(stitch.clone());
        }
        if let Some(marker) = self.observation.body_avoidance.as_mut() {
            marker.stitch = Some(stitch);
        }
    }
    pub fn directed_rejoin_stitch_current(&self, revision: u64, speed: Option<f32>) -> bool {
        let current = |stitch: &DirectedStitchAdmission| {
            stitch.revision == revision && speed == Some(stitch.speed) && stitch.assets.current()
        };
        self.observation
            .directed_admission
            .as_ref()
            .and_then(|marker| marker.stitch.as_ref())
            .is_none_or(current)
            && self
                .observation
                .body_avoidance
                .as_ref()
                .and_then(|marker| marker.stitch.as_ref())
                .is_none_or(current)
    }

    pub fn directed_rejoin_request(
        &self,
        context: GroundPreviewContext,
        current: WorldPosition,
    ) -> Option<GroundStaticJoinRequest> {
        self.has_directed_rejoin()
            .then_some(GroundStaticJoinRequest {
                context,
                current,
                ..self.observation.request
            })
    }

    pub fn has_loaded_hole(&self) -> bool {
        self.observation
            .negative
            .as_ref()
            .is_some_and(|n| n.key.kind == GroundKnownNegativeKind::LoadedSupportHole)
    }
}

impl CheckedGroundHorizon {
    /// Recheck the immutable source token for this already checked strip.
    /// This does not rebase a future pose or authorize any movement.
    pub fn captured_assets_current(&self) -> bool {
        self.assets.current()
    }
}

/// One bounded diagnostic for the exact attempted positive horizon.
#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GroundHorizonStage {
    #[default]
    Request,
    HintMeasurement,
    PositivePrefix,
    Arc,
    SurfaceAssembly,
    OriginSurface,
    LaterSurface,
    SurfaceReplay,
    Tail,
    Integrity,
    Trackability,
    Cancelled,
    Accepted,
}

#[derive(Debug, Default, serde::Serialize)]
pub struct GroundHorizonDiagnostic {
    pub stage: GroundHorizonStage,
    pub checked_steps: usize,
    pub positive_arc_yards: f32,
    pub positive_endpoint: Option<Vec3>,
    pub step_reason: Option<&'static str>,
    pub rejected_step: Option<Vec3>,
    pub rejected_step_exact_positive: Option<bool>,
    pub step_geometry: Option<serde_json::Value>,
    pub missing_surfaces: Vec<usize>,
    pub shortened_from_steps: Option<usize>,
    #[serde(skip)]
    pub separation: Option<GroundSeparationWitness>,
    #[serde(skip)]
    observed_negative: Option<Box<GroundKnownNegative>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    supported_prefix_blocker: Option<Box<SupportedPrefixBlocker>>,
    #[serde(skip)]
    cursor_indices: Vec<Option<usize>>,
}

impl GroundHorizonDiagnostic {
    pub fn supported_prefix_blocker(&self) -> Option<&SupportedPrefixBlocker> {
        self.supported_prefix_blocker.as_deref()
    }

    /// Only the same zero-positive strict Separating witness, with its
    /// captured asset identity, can seed an advisory recovery episode.
    pub fn separation_episode_blocker(&self) -> Option<SeparationEpisodeBlocker> {
        let witness = self.separation?;
        let negative = self.observed_negative.as_deref()?;
        (self.checked_steps == 0
            && self.positive_arc_yards == 0.
            && negative.key.kind == GroundKnownNegativeKind::SeparationOnly
            && negative.request == witness.request
            && negative.key.from == witness.request.current
            && negative.key.to == witness.step.next
            && !negative.assets.assets.is_empty())
        .then(|| SeparationEpisodeBlocker {
            request: negative.request,
            key: negative.key,
            assets: std::sync::Arc::new(negative.assets.clone()),
        })
    }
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
        exact_connector_terminal: false,
        connector_prefix_len: 0,
        corridor: None,
        independent_legs: None,
        pending_suffix: None,
    })
}

impl PlannedRoute {
    /// Equal physical paths can have different receipt histories. Only clones
    /// of the same graph may share an admission result.
    pub fn same_admission_candidate(&self, other: &Self) -> bool {
        fn same_graph<T: ?Sized>(a: &Option<Arc<T>>, b: &Option<Arc<T>>) -> bool {
            match (a, b) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
        }
        self == other
            && same_graph(&self.corridor, &other.corridor)
            && same_graph(&self.independent_legs, &other.independent_legs)
            && same_graph(&self.pending_suffix, &other.pending_suffix)
    }

    /// Original advisory directed graph data; not execution authority.
    pub fn directed_corridor(&self) -> Option<&[crate::detour::DirectedCorridor]> {
        self.corridor.as_deref()
    }

    pub fn directed_corridor_summary(&self) -> serde_json::Value {
        self.directed_corridor()
            .map(|legs| serde_json::Value::Array(legs.iter().map(|leg| leg.summary()).collect()))
            .unwrap_or(serde_json::Value::Null)
    }

    /// Independently captured graph legs at an unverified waypoint join.
    /// Never a connected route or a restored suffix.
    pub fn independent_directed_legs_summary(&self) -> serde_json::Value {
        self.independent_legs.as_ref().map(|legs|serde_json::json!({"join":"unknown","legs":legs.iter().map(|leg|leg.summary()).collect::<Vec<_>>(),"movement_authority":false})).unwrap_or(serde_json::Value::Null)
    }

    /// Bounded rejection identity; the hash includes every execution point
    /// and source surface, while the summary exposes only the endpoints.
    pub fn rejection_identity(&self) -> serde_json::Value {
        use std::hash::{Hash, Hasher};
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        self.map.hash(&mut hash);
        self.replan_at_end.hash(&mut hash);
        // Preserve existing raw route identities for recorded evidence;
        // verified terminal policy adds a separate discriminator only when set.
        if self.exact_connector_terminal {
            "exact_connector_terminal".hash(&mut hash);
        }
        self.connector_prefix_len.hash(&mut hash);
        for point in std::iter::once(&self.destination).chain(&self.points) {
            [point.x.to_bits(), point.y.to_bits(), point.z.to_bits()].hash(&mut hash);
        }
        for surface in &self.surfaces {
            format!("{surface:?}").hash(&mut hash);
        }
        serde_json::json!({"identity":hash.finish(),"map":self.map,"goal":self.destination,
            "point_count":self.points.len(),"first":self.points.first(),"last":self.points.last(),
            "first_surface":self.surfaces.first(),"last_surface":self.surfaces.last(),
            "connector_prefix_len":self.connector_prefix_len,"replan_at_end":self.replan_at_end,
            "exact_connector_terminal":self.exact_connector_terminal})
    }

    pub fn points(&self) -> &[Vec3] {
        &self.points
    }

    /// Exact semantic or navigation-only target retained by this proof.
    pub fn targets(&self, destination: Vec3) -> bool {
        self.destination == destination
    }

    /// Complete metadata for one checked executable segment only.
    pub fn checked_segment_surfaces(&self) -> Option<&[Option<RouteSurface>]> {
        (self.connector_prefix_len == self.points.len() && self.surfaces.len() == self.points.len())
            .then_some(&self.surfaces)
    }

    /// Bounded exact route geometry for a candidate-rejection diagnostic.
    pub fn history_prefix_snapshot(&self, origin: Vec3, through_index: usize) -> serde_json::Value {
        let mut prior = origin;
        let mut arc = 0.;
        serde_json::Value::Array(self.points.iter().zip(&self.surfaces).enumerate().take(96)
            .map_while(|(index,(&point,surface))| {
                arc+=prior.distance(point);
                prior=point;
                (arc <=16. || index <= through_index.saturating_add(1))
                    .then(||serde_json::json!({"index":index,"point":point,"arc":arc,"surface":surface,"checked_connector_point":index<self.connector_prefix_len}))
            }).collect())
    }

    /// Only the checked connector is present; retain the original goal and
    /// request a new plan once its final checked pose is reached.
    pub fn requires_replan_at_end(&self) -> bool {
        self.replan_at_end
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

/// Project a witnessed blocked endpoint onto the base polyline. Select
/// nearby forward arc anchors, with fallback distances for sparse geometry,
/// bends, short corridors and a blocked first rejoin point.
fn local_connector_targets(start: Vec3, points: &[Vec3], blocked: Vec3) -> Option<Vec<Vec3>> {
    let mut origin = start;
    let mut arc = 0.;
    let mut nearest = (f32::INFINITY, 0.);
    for &point in points {
        let length = origin.distance(point);
        if length > 0.001 {
            let projected = connector_segment_projection(blocked, origin, point);
            let distance = projected.distance(blocked);
            if distance < nearest.0 {
                nearest = (distance, arc + origin.distance(projected));
            }
        }
        arc += length;
        origin = point;
    }
    if !arc.is_finite() || arc < 0.5 || !nearest.0.is_finite() {
        return None;
    }
    let mut targets = Vec::new();
    for offset in [4., 8., 12., 16., 24.] {
        let mut remaining = (nearest.1 + offset).min(arc);
        origin = start;
        for &point in points {
            let length = origin.distance(point);
            if length > 0.001 && remaining <= length {
                let f = remaining / length;
                origin = Vec3::new(
                    origin.x + (point.x - origin.x) * f,
                    origin.y + (point.y - origin.y) * f,
                    origin.z + (point.z - origin.z) * f,
                );
                break;
            }
            remaining -= length;
            origin = point;
        }
        if targets.last() != Some(&origin) {
            targets.push(origin);
        }
    }
    Some(targets)
}

fn connector_segment_projection(point: Vec3, from: Vec3, to: Vec3) -> Vec3 {
    let delta = Vec3::new(to.x - from.x, to.y - from.y, to.z - from.z);
    let length = from.distance(to);
    if length <= 0.001 {
        return from;
    }
    let fraction = (((point.x - from.x) * delta.x
        + (point.y - from.y) * delta.y
        + (point.z - from.z) * delta.z)
        / (length * length))
        .clamp(0., 1.);
    Vec3::new(
        from.x + delta.x * fraction,
        from.y + delta.y * fraction,
        from.z + delta.z * fraction,
    )
}

/// Find the closest local contiguous base-route arc. Limit the search to
/// the obstruction neighborhood, so a distant fold cannot establish progress.
fn local_connector_route_arc(
    start: Vec3,
    points: &[Vec3],
    point: Vec3,
    max_arc: f32,
) -> (f32, f32) {
    let mut from = start;
    let mut arc = 0.;
    let mut best = (0., f32::INFINITY);
    for &to in points {
        let length = from.distance(to);
        if length > 0.001 {
            let limit = ((max_arc - arc) / length).clamp(0., 1.);
            let end = Vec3::new(
                from.x + (to.x - from.x) * limit,
                from.y + (to.y - from.y) * limit,
                from.z + (to.z - from.z) * limit,
            );
            let projected = connector_segment_projection(point, from, end);
            let distance = point.distance(projected);
            if distance < best.1 {
                best = (arc + from.distance(projected), distance);
            }
            if arc + length >= max_arc {
                break;
            }
            arc += length;
        }
        from = to;
    }
    best
}

struct LocalConnectorGeometry {
    graph: Option<Arc<[crate::detour::DirectedCorridor]>>,
    start: WorldPosition,
    destination: Vec3,
    targets: Vec<Vec3>,
    blocked: (WorldPosition, Vec3),
    base_points: Vec<Vec3>,
    blocked_arc: f32,
}

impl LocalConnectorGeometry {
    fn arc(&self, point: Vec3) -> (f32, f32) {
        local_connector_route_arc(
            self.start.point,
            &self.base_points,
            point,
            self.blocked_arc + 16.,
        )
    }

    fn score(&self, point: Vec3) -> f32 {
        let approach = self
            .targets
            .iter()
            .enumerate()
            .map(|(i, target)| point.distance(*target) + i as f32 * 1.5)
            .fold(f32::INFINITY, f32::min);
        let projected = connector_segment_projection(point, self.blocked.0.point, self.blocked.1);
        approach + (LOCAL_CONNECTOR_CELL - point.distance(projected)).max(0.) * 2.
    }

    fn progress(&self, point: Vec3) -> f32 {
        let (arc, lateral) = self.arc(point);
        arc - lateral * 0.25
    }

    fn can_rejoin(&self, point: Vec3) -> bool {
        point.distance(self.start.point) >= 1.5
            && self.targets.iter().any(|target| {
                point.distance(*target) <= 6.
                    && self.start.point.distance(*target) - point.distance(*target) >= 1.
            })
    }
}

#[derive(Default)]
struct LocalConnectorStats {
    expanded: usize,
    proven: usize,
}

/// Append exact contiguous checked points. Do not reintroduce the start of
/// a prior leg or let a new leg retrace an already accepted connector.
fn append_local_connector_leg(prefix: &PlannedRoute, leg: PlannedRoute) -> Option<PlannedRoute> {
    if prefix.points.last() != leg.points.first()
        || leg.points.len() < 2
        || leg.integrity_issue().is_some()
        || prefix.points.is_empty()
        || leg.points.iter().skip(1).any(|point| {
            prefix.points[..prefix.points.len().saturating_sub(2)]
                .iter()
                .any(|prior| prior.distance(*point) <= 0.10)
        })
    {
        return None;
    }
    let mut joined = prefix.clone();
    joined.corridor = None;
    joined.independent_legs = None;
    joined.pending_suffix = None;
    *joined.surfaces.last_mut()? = *leg.surfaces.first()?;
    joined.points.extend(leg.points.into_iter().skip(1));
    joined.surfaces.extend(leg.surfaces.into_iter().skip(1));
    joined.connector_prefix_len = joined.points.len();
    joined.integrity_issue().is_none().then_some(joined)
}

/// A reserved alternate may complete the rejoin or extend the actual
/// previously checked prefix. A different partial is not evidence that the
/// primary branch was inferior just because its projection looks closer.
fn preserve_connector_fallback(
    candidate: PlannedRoute,
    best: &mut Option<PlannedRoute>,
) -> Option<PlannedRoute> {
    if !candidate.replan_at_end {
        return Some(candidate);
    }
    if best.as_ref().is_none_or(|prior| {
        candidate.points.len() > prior.points.len() && candidate.points.starts_with(&prior.points)
    }) {
        *best = Some(candidate);
    }
    None
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LocalConnectorSearchProfile {
    Legacy,
    AheadExactStatic,
}
impl LocalConnectorSearchProfile {
    fn limits(self) -> (usize, usize) {
        match self {
            Self::Legacy => (64, 128),
            Self::AheadExactStatic => (160, 320),
        }
    }
}
struct LocalConnectorSearchControl<'a> {
    // Finite probe profiles, all subject to explicit cancellation and shared work caps.
    profile: LocalConnectorSearchProfile,
    cancelled: &'a dyn Fn() -> bool,
    expired: &'a dyn Fn() -> bool,
    admit: &'a dyn Fn(&PlannedRoute) -> bool,
}

/// The grid search owns candidate ordering, continuity and budget fallback.
/// The production proof adapter owns all physical validation.
fn search_local_connector(
    geometry: &LocalConnectorGeometry,
    seed: Option<(WorldPosition, PlannedRoute)>,
    control: LocalConnectorSearchControl<'_>,
    mut prove_leg: impl FnMut(WorldPosition, Vec3) -> Option<(WorldPosition, PlannedRoute)>,
    mut try_rejoin: impl FnMut(WorldPosition, &PlannedRoute) -> Option<PlannedRoute>,
    stats: &mut LocalConnectorStats,
) -> Option<PlannedRoute> {
    let LocalConnectorSearchControl {
        profile,
        cancelled,
        expired,
        admit,
    } = control;
    if cancelled() || (expired() && seed.is_none()) {
        return None;
    }
    let stopped = || cancelled() || expired();
    let start = geometry.start;
    let (origin, prefix) = match seed {
        Some(seed) => seed,
        None => (
            start,
            planned_route(
                start.map,
                geometry.destination,
                vec![start.point],
                vec![None],
            )
            .ok()?,
        ),
    };
    let mut frontier = std::collections::BinaryHeap::new();
    let mut seen = std::collections::HashMap::from([((0, 0), vec![origin.point.z])]);
    let mut nodes = vec![(origin, prefix, 0_f32)];
    // Keep a finite, ordered set of proven partial alternatives. Admission
    // runs only on finished rejoin candidates or this final shortlist.
    let mut best = Vec::<(f32, PlannedRoute)>::new();
    frontier.push((0, 0, 0, 0));
    let initial_progress = geometry.progress(start.point);
    let record_partial =
        |pose: WorldPosition, plan: &PlannedRoute, best: &mut Vec<(f32, PlannedRoute)>| {
            const PARTIAL_SHORTLIST: usize = 4;
            let progress = geometry.progress(pose.point) - initial_progress;
            tracing::trace!(
                connector_failure = "partial_candidate_screen",
                ?pose,
                progress,
                lateral = geometry.arc(pose.point).1
            );
            if progress >= 1.5
                && geometry.arc(pose.point).1 <= 2.5
                && pose.point.distance(start.point) >= LOCAL_CONNECTOR_CELL - 0.25
            {
                let index = best
                    .iter()
                    .position(|(prior, _)| progress > *prior)
                    .unwrap_or(best.len());
                if index >= PARTIAL_SHORTLIST {
                    return;
                }
                let mut partial = plan.clone();
                partial.replan_at_end = true;
                partial.exact_connector_terminal = true;
                if best.iter().any(|(_, prior)| *prior == partial) {
                    return;
                }
                best.insert(index, (progress, partial));
                best.truncate(PARTIAL_SHORTLIST);
            }
        };
    if nodes[0].1.points.len() > 1 {
        record_partial(origin, &nodes[0].1, &mut best);
    }
    let (max_expanded, max_proven) = profile.limits();
    let already_expanded = if profile == LocalConnectorSearchProfile::Legacy {
        0
    } else {
        stats.expanded
    };
    for _ in already_expanded..max_expanded {
        if stopped() || stats.proven >= max_proven {
            break;
        }
        let Some((_, index, x, y)) = frontier.pop() else {
            break;
        };
        let (pose, prefix, cost) = nodes[index].clone();
        stats.expanded += 1;
        tracing::trace!(index,score=geometry.score(pose.point),?pose.point,"local connector frontier node");
        if index != 0
            && geometry.can_rejoin(pose.point)
            && let Some(joined) = try_rejoin(pose, &prefix)
            && !stopped()
            && joined.integrity_issue().is_none()
        {
            if !joined.replan_at_end {
                if admit(&joined) && !cancelled() {
                    return Some(joined);
                }
            } else {
                let checked_end = WorldPosition {
                    point: *joined.points.last()?,
                    ..pose
                };
                record_partial(checked_end, &joined, &mut best);
            }
        }
        let at_cell = |dx, dy| {
            Vec3::new(
                origin.point.x + (x + dx) as f32 * LOCAL_CONNECTOR_GRID,
                origin.point.y + (y + dy) as f32 * LOCAL_CONNECTOR_GRID,
                pose.point.z,
            )
        };
        let mut directions = [
            (1, 0),
            (-1, 0),
            (0, 1),
            (0, -1),
            (1, 1),
            (-1, -1),
            (1, -1),
            (-1, 1),
        ];
        directions.sort_by(|&(ax, ay), &(bx, by)| {
            geometry
                .score(at_cell(ax * 4, ay * 4))
                .total_cmp(&geometry.score(at_cell(bx * 4, by * 4)))
        });
        // Prefer the coarse room grid; refine when no coarse direction proves.
        for stride in [4, 2, 1] {
            let mut admitted = false;
            for (dx, dy) in directions {
                if stopped() {
                    break;
                }
                let (cx, cy) = (x + dx * stride, y + dy * stride);
                if seen.get(&(cx, cy)).is_some_and(|floors| {
                    floors
                        .iter()
                        .any(|z| (pose.point.z - z).abs() <= crate::vmap::FLOOR_MATCH_YARDS)
                }) {
                    continue;
                }
                let Some((end, leg)) = prove_leg(pose, at_cell(dx * stride, dy * stride)) else {
                    continue;
                };
                if cancelled()
                    || leg.points.last() != Some(&end.point)
                    || end.point.distance(pose.point) < 0.15
                {
                    continue;
                }
                let Some(plan) = append_local_connector_leg(&prefix, leg) else {
                    tracing::trace!(connector_failure = "grid_append", ?pose, ?end);
                    continue;
                };
                if !RouteCursor::tracks_connector(&plan) {
                    tracing::trace!(connector_failure = "grid_trackability", ?pose, ?end);
                    continue;
                }
                seen.entry((cx, cy)).or_default().push(end.point.z);
                stats.proven += 1;
                admitted = true;
                record_partial(end, &plan, &mut best);
                let next_cost = cost + pose.point.distance(end.point);
                frontier.push((
                    -((geometry.score(end.point) * 1.5 + next_cost) * 100.) as i32,
                    nodes.len(),
                    cx,
                    cy,
                ));
                nodes.push((end, plan, next_cost));
            }
            if admitted {
                break;
            }
        }
    }
    for (_, plan) in best {
        if cancelled() {
            return None;
        }
        if admit(&plan) && !cancelled() {
            return Some(plan);
        }
    }
    None
}

#[derive(Clone)]
struct GeometryEvidence {
    recorded_at: Instant,
    route_revision: Option<u64>,
    map: u32,
    probes: Option<Vec<[f32; 3]>>,
    sample: Option<LocalGeometrySample>,
    assessment: Option<LocalRouteAssessment>,
    static_clearance: Option<StaticClearance>,
    static_blocker: Option<String>,
    shortened_for_static_obstruction: bool,
    ground_contact_failure: Option<GroundContactFailure>,
    exact_assets: Option<VisionAssetEvidence>,
}

impl GeometryEvidence {
    fn assets_current(&self) -> bool {
        self.exact_assets
            .as_ref()
            .is_some_and(VisionAssetEvidence::current)
            && self
                .sample
                .as_ref()
                .is_some_and(LocalGeometrySample::assets_current)
    }
    // Shape only, from the same original MMAP sweep. This is not a
    // positive support or collision result; it determines whether a
    // separately captured supported-prefix negative can be examined.
    fn supported_prefix_shape(&self, from: WorldPosition) -> Option<usize> {
        if self.map != from.map
            || !self.assets_current()
            || self.assessment != Some(LocalRouteAssessment::Blocked)
            || !self
                .static_clearance
                .is_none_or(|c| c == StaticClearance::Unknown)
            || self.ground_contact_failure.is_some()
        {
            return None;
        }
        let probes = self.probes.as_ref()?;
        let sample = self.sample.as_ref()?;
        if probes.first() != Some(&[from.point.x, from.point.y, from.point.z])
            || probes.len() != sample.points.len()
            || probes.len() != sample.exact_surfaces.len()
            || !sample
                .points
                .iter()
                .all(|p| p.available && p.tile.is_some())
            || sample.assess(Instant::now(), LOCAL_VISION_MAX_DROP_YARDS)
                != LocalRouteAssessment::Blocked
        {
            return None;
        }
        let supported = sample.points.iter().position(|p| p.height.is_none())?;
        if supported < 2
            || !sample.points[supported..]
                .iter()
                .all(|p| p.height.is_none() && p.polygon.is_none())
            || sample.exact_surfaces[supported..]
                .iter()
                .any(Option::is_some)
        {
            return None;
        }
        let named = sample.exact_surfaces.first().copied().flatten()?;
        if sample.exact_surfaces[..supported].iter().any(|surface| {
            !surface.is_some_and(|surface| {
                surface.same_ground_identity(named)
                    && surface.kind == crate::detour::SurfaceKind::Ground
                    && surface.height.is_finite()
            })
        }) {
            return None;
        }
        let [x, y, z] = probes[supported - 1];
        let prefix_to = Vec3::new(x, y, z);
        (prefix_to != from.point
            && local_segment_points(from.point, prefix_to)?.as_slice() == &probes[..supported])
            .then_some(supported)
    }

    fn loaded_support_hole(&self, from: WorldPosition) -> Option<(Vec3, [RouteSurface; 2])> {
        let probes = self.probes.as_ref()?;
        let sample = self.sample.as_ref()?;
        let points = &sample.points;
        if self.map != from.map
            || !self.assets_current()
            || self.assessment != Some(LocalRouteAssessment::Blocked)
            || !self
                .static_clearance
                .is_none_or(|c| c == StaticClearance::Unknown)
            || probes.first() != Some(&[from.point.x, from.point.y, from.point.z])
            || points.len() < 4
            || points.len() != probes.len()
            || !points.iter().all(|p| p.available)
            || !points.first()?.height.is_some_and(f32::is_finite)
            || !points.last()?.height.is_some_and(f32::is_finite)
            || !points[1..points.len() - 1].windows(2).any(|pair| {
                pair.iter()
                    .all(|p| p.height.is_none() && p.polygon.is_none())
            })
        {
            return None;
        }
        let (a, b) = (
            sample.exact_surfaces.first().copied().flatten()?,
            sample.exact_surfaces.last().copied().flatten()?,
        );
        if a.kind != crate::detour::SurfaceKind::Ground
            || b.kind != crate::detour::SurfaceKind::Ground
        {
            return None;
        }
        let [x, y, z] = *probes.last()?;
        Some((Vec3::new(x, y, z), [a, b]))
    }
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

/// Immutable bounded source identity of an advisory local survey. It never
/// grants execution authority; every step retains the independent proof.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisionAssetEvidence {
    origin_surface: Option<crate::detour::SurfaceIdentity>,
    assets: std::collections::BTreeMap<std::path::PathBuf, crate::terrain::AssetIdentity>,
}
impl VisionAssetEvidence {
    /// The supported, unambiguous floor selected at the actual survey origin.
    pub fn origin_surface(&self) -> Option<crate::detour::SurfaceIdentity> {
        self.origin_surface
    }

    /// Retain the bounded union of the static inputs used by nearby surveys.
    /// A changed file, disjoint asset set or exceeded bound invalidates the
    /// older advisory history. The caller discards it on failure.
    pub fn include_current_survey(&mut self, next: &Self) -> bool {
        self.current()
            && self
                .assets
                .keys()
                .any(|path| next.assets.contains_key(path))
            && self.collect(next.assets.iter().map(|(path, id)| (path.clone(), *id)))
    }

    pub(crate) fn from_exact_assets<T: Into<crate::asset::AssetRevision>>(
        assets: impl IntoIterator<Item = (std::path::PathBuf, (u64, T))>,
    ) -> Option<Self> {
        let mut token = Self {
            origin_surface: None,
            assets: Default::default(),
        };
        token.collect(assets).then_some(token)
    }

    const MAX_ASSETS: usize = 64;
    fn collect<T: Into<crate::asset::AssetRevision>>(
        &mut self,
        assets: impl IntoIterator<Item = (std::path::PathBuf, (u64, T))>,
    ) -> bool {
        for (path, (len, revision)) in assets {
            let identity = (len, revision.into());
            if self.assets.get(&path).is_some_and(|old| *old != identity) {
                return false;
            }
            self.assets.insert(path, identity);
            if self.assets.len() > Self::MAX_ASSETS {
                return false;
            }
        }
        true
    }
    pub fn current(&self) -> bool {
        !self.assets.is_empty()
            && self.assets.len() <= Self::MAX_ASSETS
            && self
                .assets
                .iter()
                .all(|(path, identity)| crate::terrain::asset_identity(path) == Some(*identity))
    }
}

#[derive(Clone)]
pub struct MovementController {
    terrain: TerrainSampler,
    vmaps_dir: std::path::PathBuf,
    entrance_catalog: Option<Arc<EntranceCatalog>>,
    floors: Arc<Mutex<crate::vmap::FloorCache>>,
    maximum_step: f32,
    capture_exact_assets: bool,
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
        controller.load_entrance_catalog();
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
            entrance_catalog: None,
            floors: Default::default(),
            maximum_step: 1.5,
            capture_exact_assets: false,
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

    /// Read-only exact snapshot, no geometry query or movement authority.
    /// The lane has already validated accepted pose and installed ownership.
    // exact incoming installed proof token, read-only; no cursor advance.
    pub fn stage_install_assets(
        &self,
        current: WorldPosition,
        revision: u64,
        request: GroundStaticJoinRequest,
    ) -> Option<VisionAssetEvidence> {
        let route = lock_recover(&self.route);
        let route = route.as_ref()?;
        let token = route.checked_install_proof.as_ref()?;
        if route.revision != revision
            || route.map != current.map
            || route.destination != request.destination
            || route.points.last() != Some(&request.current.point)
            || !route.matches(current, request.destination)
            || route.connector_end_policy != ConnectorEndPolicy::CheckedEndpoint
            || route.connector_prefix_len != route.points.len()
            || !route.replan_at_end
            || !token.request.context.matches(request.context)
            || token.request.destination != request.destination
            || token.request.acceptable_range != request.acceptable_range
            || token.request.use_3d_arrival != request.use_3d_arrival
            || !token.assets.current()
        {
            return None;
        }
        Some(token.assets.as_ref().clone())
    }

    pub fn capture_ground_cursor_stitch(
        &self,
        current: WorldPosition,
        revision: u64,
        request: GroundStaticJoinRequest,
    ) -> Option<GroundCursorStitch> {
        let GroundStaticJoinRequest {
            context,
            current: seam,
            destination,
            acceptable_range,
            use_3d_arrival,
            ..
        } = request;
        if seam.map != current.map {
            return None;
        }
        let seam = seam.point;
        let mut route = lock_recover(&self.route).as_ref()?.clone();
        let token = route.checked_install_proof.as_ref()?;
        if route.revision != revision
            || route.map != current.map
            || route.destination != destination
            || route.points.last() != Some(&seam)
            || route.connector_end_policy != ConnectorEndPolicy::CheckedEndpoint
            || route.connector_prefix_len != route.points.len()
            || !route.replan_at_end
            || !route.matches(current, destination)
            || route.points.contains(&current.point)
            || !token.request.context.matches(context)
            || token.request.destination != destination
            || token.request.acceptable_range != acceptable_range
            || token.request.use_3d_arrival != use_3d_arrival
        {
            return None;
        }
        let origin_surface = self.observed_step_support_surface(current)?;
        route.advance_checked_contact_index(current.point);
        let index = route.index;
        let contact = *route.points.get(index)?;
        if index == 0
            || route.points.iter().filter(|&&p| p == contact).count() != 1
            || route
                .near_exact_intermediate_contact(current.point)
                .is_some()
                && !route.intermediate_forward_gap(current.point, contact)
        {
            return None;
        }
        let remaining_after_contact = route.points[index..]
            .windows(2)
            .map(|p| p[0].distance(p[1]))
            .sum::<f32>();
        if !remaining_after_contact.is_finite()
            || remaining_after_contact <= 0.
            || remaining_after_contact > 10.
        {
            return None;
        }
        Some(GroundCursorStitch {
            route,
            current,
            origin_surface,
            index,
            remaining_after_contact,
        })
    }

    /// Worker-only strict current-to-contact stitch. The unchanged installed
    /// suffix remains advisory projected history, never observed movement.
    pub fn prove_ground_cursor_stitch(
        &self,
        snapshot: GroundCursorStitch,
        stopped: &(dyn Fn() -> bool + Sync),
        allowed: impl Fn(WorldPosition, Vec3) -> bool,
    ) -> Option<GroundCursorStitchProof> {
        let navigation = self.navigation.as_ref()?;
        let GroundCursorStitch {
            route,
            current,
            origin_surface,
            index,
            ..
        } = snapshot;
        let revision = route.revision;
        let token = route.checked_install_proof.as_ref()?;
        if stopped()
            || !token.assets.current()
            || self.installed_route_revision() != Some(revision)
            || !navigation.checked_route_assets_current(route.map, &route.points, &route.surfaces)
        {
            return None;
        }
        let xyz = |p: Vec3| [p.x, p.y, p.z];
        navigation.exact_own_ground_surface_current(origin_surface, xyz(current.point))?;
        let contact = *route.points.get(index)?;
        let mut probe = self.isolated_probe(0.7);
        probe.capture_exact_assets = true;
        *lock_recover(&probe.route) = Some(route.clone());
        let cs = route.surfaces.get(index).copied().flatten()?;
        navigation.exact_own_ground_surface_current(cs, xyz(contact))?;
        let mut points = vec![current.point];
        let mut here = current;
        let mut assets = (*token.assets).clone();
        let target = RouteStepTarget {
            waypoint: contact,
            index,
            final_waypoint: false,
        };
        // Same normal first routed step; only exact tiny residual remains.
        let first = probe
            .checked_routed_ground_step(navigation, here, target, 0., true)
            .ok()??;
        if here.point.distance(first.next) > 0.7
            || !allowed(here, first.next)
            || !probe.strictly_clear_ground_step(here, first.next)
            || stopped()
        {
            return None;
        }
        assets
            .collect(
                lock_recover(&probe.geometry)
                    .as_ref()?
                    .exact_assets
                    .as_ref()?
                    .assets
                    .clone(),
            )
            .then_some(())?;
        points.push(first.next);
        here.point = first.next;
        if here.point != contact {
            let gap = here.point.distance(contact);
            let (dx, dy) = (contact.x - current.point.x, contact.y - current.point.y);
            let (rx, ry) = (contact.x - here.point.x, contact.y - here.point.y);
            if gap <= 0.
                || gap > 0.7
                || rx.hypot(ry) <= 0.
                || dx * rx + dy * ry <= 0.
                || !allowed(here, contact)
                || stopped()
            {
                return None;
            }
            let residual_result = probe.validate_local_geometry(
                navigation,
                here,
                MovementStep {
                    next: contact,
                    ground_heights: None,
                    remaining: gap,
                    remaining_basis: RouteDistanceBasis::ThreeD,
                    remaining_target: contact,
                },
            );
            if residual_result.is_ok() && probe.strictly_clear_ground_step(here, contact) {
                assets
                    .collect(
                        lock_recover(&probe.geometry)
                            .as_ref()?
                            .exact_assets
                            .as_ref()?
                            .assets
                            .clone(),
                    )
                    .then_some(())?;
            } else {
                // The ordinary tiny residual is still rejected. A different
                // pair of strictly checked forward steps may reach the exact
                // contact for projected history, without crediting a receipt.
                if !matches!(residual_result, Err(NavigationError::FloorDiscontinuity))
                    || gap >= ROUTED_WAYPOINT_CONTACT_EPSILON
                    || stopped()
                {
                    return None;
                }
                let request = GroundStaticJoinRequest {
                    current,
                    maximum_step: 0.7,
                    ..token.request
                };
                let make = |cap| {
                    let mut probe = self.isolated_probe(cap);
                    probe.capture_exact_assets = true;
                    *lock_recover(&probe.route) = Some(route.clone());
                    probe
                };
                let step = |probe: &Self, pose: WorldPosition| {
                    if stopped() {
                        return None;
                    }
                    probe
                        .checked_routed_ground_step(navigation, pose, target, 0., true)
                        .ok()
                        .flatten()
                };
                let (short, pair_assets) =
                    [0.25_f32, 1. / 3., 0.5].into_iter().find_map(|fraction| {
                        let (short, _, pair_assets) = Self::prove_short_contact_pair(
                            request,
                            contact,
                            fraction,
                            &token.assets,
                            &make,
                            &step,
                        )?;
                        let short_pose = WorldPosition {
                            point: short.next,
                            ..current
                        };
                        let (dx, dy) = (contact.x - current.point.x, contact.y - current.point.y);
                        let (sx, sy) = (
                            short.next.x - current.point.x,
                            short.next.y - current.point.y,
                        );
                        (dx * sx + dy * sy > 0.
                            && RouteCursor::contact_ahead(current.point, short.next, contact)
                            && short.next.distance(contact) <= request.maximum_step
                            && allowed(current, short.next)
                            && allowed(short_pose, contact)
                            && !stopped())
                        .then_some((short, pair_assets))
                    })?;
                points.truncate(1);
                points.push(short.next);
                assets = pair_assets;
            }
            points.push(contact);
        }
        for pair in route.points[index..].windows(2) {
            if stopped()
                || !allowed(
                    WorldPosition {
                        point: pair[0],
                        ..current
                    },
                    pair[1],
                )
            {
                return None;
            }
            points.push(pair[1]);
        }
        if stopped() || !assets.current() || self.installed_route_revision() != Some(revision) {
            return None;
        }
        Some(GroundCursorStitchProof {
            points,
            assets: Arc::new(assets),
            revision,
        })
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
            "point_count":route.points.len(),"waypoints":&route.points[start..end],"truncated":end<route.points.len(),"measurements":route.measurements,"replan_at_end":route.replan_at_end}),
        )
    }

    /// Advisory suffix for damage reassessment. Provides no movement permission.
    pub fn remaining_hazard_path(
        &self,
        current: WorldPosition,
        destination: Vec3,
    ) -> Option<Vec<Vec3>> {
        let guard = lock_recover(&self.route);
        let route = guard.as_ref().filter(|r| {
            r.matches(current, destination) && r.destination == destination && !r.replan_at_end
        })?;
        Some(route.points.get(route.index..)?.to_vec())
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
            route.matches(current, destination)
                && route.destination == destination
                && !route.replan_at_end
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
        let revision = self.installed_route_revision();
        let guard = lock_recover(&self.geometry);
        let evidence = guard.as_ref()?;
        let first = evidence.probes.as_ref()?.first()?;
        if evidence.map != current.map
            || evidence.route_revision != revision
            || !evidence.assets_current()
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
    /// Recheck the exact witnessed direction on current assets before
    /// invoking the existing bounded, Clear-first recovery planner.
    pub fn plan_separation_recovery(
        &self,
        witness: GroundSeparationWitness,
        context: GroundPreviewContext,
        current: WorldPosition,
        goal: Vec3,
        cancelled: &(dyn Fn() -> bool + Sync),
        allowed: impl Fn(&PlannedRoute, Vec3) -> bool,
    ) -> Result<Option<(Vec3, PlannedRoute)>, NavigationError> {
        self.plan_ranked_separation_recovery(witness, context, current, goal, cancelled, |p, n| {
            allowed(p, n).then_some(RecoveryDeparture::Preferred)
        })
    }

    // Check the exact original typed separating witness against current
    // geometry. Used by both the legacy recovery search and the optional
    // entrance-aligned search; no predicted prior contact is authority.
    fn revalidate_separation_witness(
        &self,
        witness: GroundSeparationWitness,
        context: GroundPreviewContext,
        current: WorldPosition,
        goal: Vec3,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> bool {
        if cancelled() || !witness.matches(context, current, goal) {
            return false;
        }
        let Some(navigation) = self.navigation.as_ref() else {
            return false;
        };
        let probe = self.isolated_probe(witness.request.maximum_step);
        if probe
            .validate_local_geometry(navigation, current, witness.step)
            .is_err()
            || !probe.positively_checked_ground_step(current, witness.step.next)
            || !lock_recover(&probe.geometry)
                .as_ref()
                .is_some_and(|e| e.static_clearance == Some(StaticClearance::Separating))
            || cancelled()
        {
            return false;
        }
        true
    }

    /// None rejects the step. A permitted retreat remains available if the
    /// search cannot prove a preferred step of equal or better clearance.
    pub fn plan_ranked_separation_recovery(
        &self,
        witness: GroundSeparationWitness,
        context: GroundPreviewContext,
        current: WorldPosition,
        goal: Vec3,
        cancelled: &(dyn Fn() -> bool + Sync),
        classify: impl Fn(&PlannedRoute, Vec3) -> Option<RecoveryDeparture>,
    ) -> Result<Option<(Vec3, PlannedRoute)>, NavigationError> {
        if !self.revalidate_separation_witness(witness, context, current, goal, cancelled) {
            return Ok(None);
        }
        let heading = (goal.y - current.point.y).atan2(goal.x - current.point.x);
        self.ranked_short_recovery(current, heading, cancelled, classify)
    }

    pub fn plan_short_obstruction_recovery(
        &self,
        current: WorldPosition,
        heading: f32,
        cancelled: &(dyn Fn() -> bool + Sync),
        allowed: impl Fn(&PlannedRoute, Vec3) -> bool,
    ) -> Result<Option<(Vec3, PlannedRoute)>, NavigationError> {
        self.ranked_short_recovery(current, heading, cancelled, |p, n| {
            allowed(p, n).then_some(RecoveryDeparture::Preferred)
        })
    }

    fn ranked_short_recovery(
        &self,
        current: WorldPosition,
        heading: f32,
        cancelled: &(dyn Fn() -> bool + Sync),
        classify: impl Fn(&PlannedRoute, Vec3) -> Option<RecoveryDeparture>,
    ) -> Result<Option<(Vec3, PlannedRoute)>, NavigationError> {
        if !current.point.is_finite() || !heading.is_finite() {
            return Err(NavigationError::InvalidCoordinate);
        }
        let work = PlanningWork::default();
        let stopped = || cancelled() || !work.take_checkpoint();
        let probe = self.isolated_probe(0.7);
        let mut best = None;
        let mut best_rank = None;
        // Retain the exact existing coarse and fine order and candidate cap.
        // A 22.5-degree bracket stores independently checked physical
        // evidence even if the caller rejects its heading or risk.
        let mut coarse_evidence = [None; 16];
        for (distance, offset) in [
            (0.7, 0.),
            (0.7, 0.5),
            (0.7, -0.125),
            (0.7, 0.125),
            (0.7, -0.25),
            (0.7, 0.25),
            (1.0, 0.),
        ] {
            for index in [0, 1, 7, 2, 6, 3, 5, 4] {
                if cancelled() {
                    return Err(NavigationError::RoutePlanningCancelled);
                }
                let coarse = offset == 0. || offset == 0.5;
                let slot = index * 2;
                if !coarse {
                    let adjacent = if offset < 0. {
                        (slot + 15) % 16
                    } else {
                        (slot + 1) % 16
                    };
                    if !short_recovery_refines_band(
                        coarse_evidence[slot],
                        coarse_evidence[adjacent],
                    ) {
                        continue;
                    }
                }
                if stopped() {
                    return Ok(best);
                }
                let angle = heading + (index as f32 + offset) * std::f32::consts::FRAC_PI_4;
                let Some((goal, plan, step)) =
                    self.short_ground_candidate(&probe, current, angle, distance, true, &stopped)
                else {
                    continue;
                };
                // The exact first step has independently sampled ground
                // and body evidence; a caller's policy veto cannot turn
                // that physical clearance into an unknown bracket.
                let clearance = match lock_recover(&probe.geometry)
                    .as_ref()
                    .and_then(|e| e.static_clearance)
                {
                    Some(value @ (StaticClearance::Clear | StaticClearance::Separating)) => value,
                    _ => continue,
                };
                if distance == 0.7 && coarse {
                    coarse_evidence[(slot + usize::from(offset == 0.5)) % 16] = Some(clearance);
                }
                let Some(departure) = classify(&plan, step.next) else {
                    continue;
                };
                if cancelled() {
                    return Err(NavigationError::RoutePlanningCancelled);
                }
                if stopped() {
                    return Ok(best);
                }
                let clear = clearance == StaticClearance::Clear;
                if clear && departure == RecoveryDeparture::Preferred {
                    return Ok(Some((goal, plan)));
                }
                // Keep clearance primary and preserve probe order on ties.
                let rank = (clear, departure);
                if best_rank.is_none_or(|old| rank > old) {
                    best_rank = Some(rank);
                    best = Some((goal, plan));
                }
            }
        }
        if cancelled() {
            return Err(NavigationError::RoutePlanningCancelled);
        }
        Ok(best)
    }

    /// The same bounded local route and first exact ground step used by
    /// ordinary short recovery. Callers decide whether Clear or Separating
    /// is eligible; this helper does not promote either.
    fn short_ground_candidate(
        &self,
        probe: &MovementController,
        current: WorldPosition,
        angle: f32,
        distance: f32,
        whole_route: bool,
        stopped: &(dyn Fn() -> bool + Sync),
    ) -> Option<(Vec3, PlannedRoute, MovementStep)> {
        let point = Vec3::new(
            current.point.x + angle.cos() * distance,
            current.point.y + angle.sin() * distance,
            current.point.z,
        );
        let goal = probe
            .project_grounded_waypoint_until(WorldPosition { point, ..current }, stopped)
            .ok()?
            .point;
        if (goal.x - point.x).hypot(goal.y - point.y) > 0.25
            || (goal.z - current.point.z).abs() > crate::vmap::FLOOR_MATCH_YARDS
        {
            return None;
        }
        let plan = probe.plan_route_cancellable(current, goal, stopped).ok()?;
        if plan.integrity_issue().is_some()
            || (whole_route
                && plan
                    .points()
                    .windows(2)
                    .map(|p| (p[1].x - p[0].x).hypot(p[1].y - p[0].y))
                    .sum::<f32>()
                    > distance + 0.35)
        {
            return None;
        }
        probe.install_route(plan.clone(), current.point);
        let step = probe
            .next_step(current, goal, 0.05, LocomotionMode::Ground)
            .ok()??;
        ((step.next.x - current.point.x).hypot(step.next.y - current.point.y) >= 0.15)
            .then_some((goal, plan, step))
    }

    fn isolated_probe(&self, maximum_step: f32) -> Self {
        // Share immutable assets/caches, never the installed route or evidence.
        let mut probe = self.clone().with_maximum_step(maximum_step);
        probe.route = Default::default();
        probe.route_revision = Default::default();
        probe.geometry = Default::default();
        probe.capture_exact_assets = false;
        probe
    }

    /// Follow consecutive checked prefixes on a private cursor. A partial
    /// horizon never proves arrival or advances the live movement receipt.
    #[allow(clippy::too_many_arguments)]
    pub fn checked_escape_steps(
        &self,
        plan: Option<&PlannedRoute>,
        mut pose: WorldPosition,
        destination: Vec3,
        maximum_step: f32,
        acceptable_range: f32,
        use_3d_arrival: bool,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Option<Vec<Vec3>> {
        if !self.has_navigation_data() {
            return None;
        }
        let probe = self.isolated_probe(maximum_step);
        if let Some(plan) = plan {
            if plan.destination != destination {
                return None;
            }
            probe.install_route(plan.clone(), pose.point);
        } else {
            let route = lock_recover(&self.route)
                .as_ref()
                .filter(|r| {
                    r.matches(pose, destination) && r.destination == destination && !r.replan_at_end
                })?
                .clone();
            *lock_recover(&probe.route) = Some(route);
        }
        let mut steps = Vec::new();
        let mut arc = 0.;
        // The private route cursor has a finite prefix/step budget even if
        // very small checked movements do not reach the desired arc.
        for _ in 0..GROUND_PREVIEW_MAX_STEPS {
            if arc >= crate::detour::VISION_RANGE_YARDS || cancelled() {
                break;
            }
            let m = probe
                .preview_installed_prefix(
                    pose,
                    destination,
                    acceptable_range,
                    use_3d_arrival,
                    GroundPreviewOptions {
                        exit_steps: Some(&mut steps),
                        ..Default::default()
                    },
                    cancelled,
                )
                .ok()?;
            arc += m.checked_arc_yards;
            match m.completion {
                GroundPreviewCompletion::Arrival => {
                    return (arc <= crate::detour::VISION_RANGE_YARDS).then_some(steps);
                }
                GroundPreviewCompletion::Horizon => pose.point = *steps.last()?,
                _ => return None,
            }
        }
        None
    }

    /// Preview a bounded checked route arc, not a chord or clearance radius.
    /// The worker's original cancellation and exact scope remain authoritative.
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
    /// Preview the exact ordinary route and retain its blocked plan/witness
    /// together. Never reconstruct a base route under another route's blocker.
    pub fn preview_ground_bypass_candidate(
        &self,
        plan: &PlannedRoute,
        request: GroundStaticJoinRequest,
        measure_room: bool,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> (
        Result<GroundPreviewMeasurement, GroundRoutePreviewFailure>,
        Option<BlockedGroundCandidate>,
    ) {
        let result = self.preview_plan_prefix(
            plan,
            GroundPreviewRequest {
                current: request.current,
                maximum_step: request.maximum_step,
                acceptable_range: request.acceptable_range,
                use_3d_arrival: request.use_3d_arrival,
            },
            measure_room,
            cancelled,
        );
        let blocked = result
            .as_ref()
            .err()
            .filter(|failure| {
                failure.static_obstruction
                    && failure.segment.is_some()
                    && !cancelled()
                    && plan.map == request.current.map
                    && plan.destination == request.destination
                    && plan.integrity_issue().is_none()
                    && !plan.replan_at_end
            })
            .map(|failure| BlockedGroundCandidate {
                scope: Arc::downgrade(&self.route),
                request,
                base: plan.clone(),
                failure: failure.clone(),
            });
        (result, blocked)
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
        let (measurement, join, _) = self.preview_current_prefix_with_join_trace(
            GroundPreviewRequest {
                current: request.current,
                maximum_step: request.maximum_step,
                acceptable_range: request.acceptable_range,
                use_3d_arrival: request.use_3d_arrival,
            },
            request.destination,
            Some(request),
        );
        (measurement, join)
    }

    /// Rolling ordinary travel may advance only the exact first Clear step of
    /// a positive prefix before an upcoming blocker. No route replacement or
    /// permission to cross the blocked segment is implied.
    pub fn preview_current_ground_prefix_for_rolling(
        &self,
        request: GroundStaticJoinRequest,
    ) -> (
        Result<GroundPreviewMeasurement, GroundRoutePreviewFailure>,
        Option<RollingGroundContinuation>,
    ) {
        let (measurement, _, continuation) = self.preview_current_prefix_with_join_trace(
            GroundPreviewRequest {
                current: request.current,
                maximum_step: request.maximum_step,
                acceptable_range: request.acceptable_range,
                use_3d_arrival: request.use_3d_arrival,
            },
            request.destination,
            Some(request),
        );
        (measurement, continuation)
    }

    fn split_successor(
        &self,
        request: GroundStaticJoinRequest,
        contact: Vec3,
        prepared: &CheckedGroundHorizon,
    ) -> Option<CheckedGroundHorizon> {
        let r = prepared.observation.request;
        let pose = WorldPosition {
            point: contact,
            ..request.current
        };
        if !r.context.matches(request.context)
            || r.current.map != pose.map
            || r.current.point != contact
            || r.destination != request.destination
            || r.acceptable_range != request.acceptable_range
            || r.use_3d_arrival != request.use_3d_arrival
            || !prepared.segment.targets(request.destination)
            || prepared.segment.points().first() != Some(&contact)
            || !prepared.captured_assets_current()
        {
            return None;
        }
        let mut successor = prepared.clone();
        self.rebase_checked_ground_horizon(&mut successor, pose)
            .then_some(successor)
    }
    pub fn split_successor_current(
        &self,
        split: &CheckedContactSplit,
        request: GroundStaticJoinRequest,
        prepared: Option<&CheckedGroundHorizon>,
    ) -> bool {
        split.successor.as_ref().is_none_or(|(id, points)| {
            prepared.is_some_and(|p| {
                Arc::ptr_eq(&p.generation, id)
                    && p.segment.points() == points
                    && self.split_successor(request, split.contact, p).is_some()
            })
        })
    }
    /// Independently prove a shorter first step and exact following contact.
    /// Both steps must be strict Clear and retain the same current asset evidence.
    /// The caller keeps responsibility for risk and any onward continuation.
    fn prove_short_contact_pair(
        request: GroundStaticJoinRequest,
        contact: Vec3,
        fraction: f32,
        base: &VisionAssetEvidence,
        make: &impl Fn(f32) -> Self,
        step: &impl Fn(&Self, WorldPosition) -> Option<MovementStep>,
    ) -> Option<(MovementStep, Self, VisionAssetEvidence)> {
        let mut assets = base.clone();
        let probe = make(request.maximum_step * fraction);
        let short = step(&probe, request.current)?;
        if request.current.point.distance(short.next) > request.maximum_step * fraction
            || short.next == request.current.point
            || short.next == contact
            || short.remaining_target != contact
            || !probe.strictly_clear_ground_step(request.current, short.next)
        {
            return None;
        }
        let a = lock_recover(&probe.geometry)
            .as_ref()?
            .exact_assets
            .clone()?;
        if !assets.include_current_survey(&a) {
            return None;
        }
        let next_probe = probe.with_maximum_step(request.maximum_step);
        let short_pose = WorldPosition {
            point: short.next,
            ..request.current
        };
        let exact = step(&next_probe, short_pose)?;
        if exact.next != contact || !next_probe.strictly_clear_ground_step(short_pose, contact) {
            return None;
        }
        let a = lock_recover(&next_probe.geometry)
            .as_ref()?
            .exact_assets
            .clone()?;
        if !assets.include_current_survey(&a) {
            return None;
        }
        Some((short, next_probe, assets))
    }

    /// A same-budget preview may stop just outside the onward polygon. Inspect
    /// the whole chord the cursor would select, solely for a negative witness.
    /// A mesh vertex identifies the bend in XY, never the physical floor Z.
    fn skipped_corner_assets(
        &self,
        clipped: WorldPosition,
        contact: Vec3,
        onward: Vec3,
    ) -> Option<VisionAssetEvidence> {
        let from = clipped.point;
        if !checked_horizon_contact_matches(from, contact) || from == contact {
            return None;
        }
        let nav = self.navigation.as_ref()?;
        let chord = [[from.x, from.y, from.z], [onward.x, onward.y, onward.z]];
        let (sample, used) = nav.local_geometry_sample_with_assets(clipped.map, &chord)?;
        let corner = nav.unsupported_corner(clipped.map, &chord, &sample.exact_surfaces)?;
        if corner.x != contact.x || corner.y != contact.y || !sample.assets_current() {
            return None;
        }
        VisionAssetEvidence::from_exact_assets(used)
    }

    /// Prove a shorter departure when the ordinary clip would skip an
    /// unsupported corner, leave a separating residual or strand a contact.
    pub fn checked_contact_split(
        &self,
        request: GroundStaticJoinRequest,
        original: MovementStep,
        attempted: usize,
        prepared: Option<&CheckedGroundHorizon>,
        allowed: impl Fn(&[Vec3]) -> bool,
    ) -> Option<CheckedContactSplit> {
        let route = lock_recover(&self.route).as_ref()?.clone();
        let contact = *route.points.get(route.index)?;
        let local = route.points.get(route.index + 1).copied();
        let token = route.checked_install_proof.as_ref()?;
        if !request.maximum_step.is_finite()
            || request.maximum_step <= 0.
            || route.index <= attempted
            || route.last_position != request.current.point
            || route.connector_end_policy != ConnectorEndPolicy::CheckedEndpoint
            || !route.matches(request.current, request.destination)
            || !token.request.context.matches(request.context)
            || token.request.destination != request.destination
            || token.request.acceptable_range != request.acceptable_range
            || token.request.use_3d_arrival != request.use_3d_arrival
            || original.remaining_target != contact
            || original.next == contact
            || !self.strictly_clear_ground_step(request.current, original.next)
            || !token.assets.current()
        {
            return None;
        }
        let make = |cap: f32| {
            let mut probe = self.isolated_probe(cap);
            probe.capture_exact_assets = true;
            *lock_recover(&probe.route) = Some(route.clone());
            probe
        };
        let step = |probe: &MovementController, pose: WorldPosition| {
            probe
                .next_step_with_3d_arrival(
                    pose,
                    request.destination,
                    request.acceptable_range,
                    LocomotionMode::Ground,
                    request.use_3d_arrival,
                )
                .ok()
                .flatten()
        };
        let original_probe = make(request.maximum_step);
        let first = step(&original_probe, request.current)?;
        if first.next != original.next
            || !original_probe.strictly_clear_ground_step(request.current, first.next)
        {
            return None;
        }
        let first_assets = lock_recover(&original_probe.geometry)
            .as_ref()?
            .exact_assets
            .clone()?;
        let clipped_pose = WorldPosition {
            point: first.next,
            ..request.current
        };
        let mut base = token.assets.as_ref().clone();
        if !base.include_current_survey(&first_assets) {
            return None;
        }
        // The clipped pose is hypothetical. Never credit it as a receipt or
        // issue a vertical correction. Prove a different pair of steps below.
        if let Some(witness) =
            local.and_then(|onward| self.skipped_corner_assets(clipped_pose, contact, onward))
        {
            if !RouteCursor::contact_ahead(route.points[route.index - 1], first.next, contact)
                || !base.include_current_survey(&witness)
            {
                return None;
            }
        } else if !route.stranded_contact(clipped_pose, request.destination, contact) {
            if local.is_none()
                && original_probe
                    .checked_horizon_endpoint_residual(clipped_pose, request.destination)
                    != Some(contact)
            {
                return None;
            }
            let next = step(&original_probe, clipped_pose)?;
            if local.is_none() && next.next != contact {
                return None;
            }
            if !original_probe.positively_checked_ground_step(clipped_pose, next.next) {
                return None;
            }
            let guard = lock_recover(&original_probe.geometry);
            let e = guard.as_ref()?;
            if e.static_clearance != Some(StaticClearance::Separating)
                || !base.include_current_survey(e.exact_assets.as_ref()?)
            {
                return None;
            }
        }
        let mut successor = None;
        let onward = if let Some(p) = local {
            p
        } else {
            let p = self.split_successor(request, contact, prepared?)?;
            if !base.include_current_survey(&p.assets) {
                return None;
            }
            successor = Some((p.generation.clone(), p.segment.points().to_vec()));
            *p.segment.points().get(1)?
        };
        for fraction in [0.25_f32, 1. / 3.] {
            let Some((short, next_probe, mut assets)) =
                Self::prove_short_contact_pair(request, contact, fraction, &base, &make, &step)
            else {
                continue;
            };
            let contact_pose = WorldPosition {
                point: contact,
                ..request.current
            };
            if successor.is_some() {
                next_probe.install_checked_horizon_route(prepared?.segment.clone(), contact);
            }
            let Some(next) = step(&next_probe, contact_pose) else {
                continue;
            };
            if next.remaining_target != onward
                || !next_probe.strictly_clear_ground_step(contact_pose, next.next)
            {
                continue;
            }
            let Some(a) = lock_recover(&next_probe.geometry)
                .as_ref()
                .and_then(|e| e.exact_assets.as_ref())
                .cloned()
            else {
                continue;
            };
            if !assets.include_current_survey(&a)
                || !assets.current()
                || !allowed(&[request.current.point, short.next, contact, next.next])
            {
                continue;
            }
            // Revalidate actual first step only. Failure restores original exact evidence.
            let nav = self.navigation.as_ref()?;
            let old = lock_recover(&self.geometry).clone();
            let valid = self
                .validate_local_geometry(nav, request.current, short)
                .is_ok()
                && self.strictly_clear_ground_step(request.current, short.next)
                && assets.current()
                && lock_recover(&self.route).as_ref().is_some_and(|r| {
                    r.revision == route.revision
                        && r.index == route.index
                        && r.last_position == route.last_position
                        && r.points == route.points
                });
            if valid {
                return Some(CheckedContactSplit {
                    successor,
                    request,
                    revision: route.revision,
                    index: route.index,
                    contact,
                    onward,
                    short,
                    assets,
                });
            }
            *lock_recover(&self.geometry) = old;
        }
        None
    }
    pub fn checked_contact_scope_current(
        &self,
        split: &CheckedContactSplit,
        request: GroundStaticJoinRequest,
    ) -> bool {
        split.request.context.matches(request.context)
            && split.request.current.map == request.current.map
            && split.request.destination == request.destination
            && split.request.acceptable_range == request.acceptable_range
            && split.request.use_3d_arrival == request.use_3d_arrival
            && split.assets.current()
            && lock_recover(&self.route).as_ref().is_some_and(|route| {
                route.revision == split.revision
                    && route.index == split.index
                    && route.destination == request.destination
                    && route.map == request.current.map
                    && route.points.get(split.index) == Some(&split.contact)
                    && route.points.get(split.index + 1)
                        == split.successor.is_none().then_some(&split.onward)
            })
    }
    pub fn checked_contact_after_receipt(
        &self,
        request: GroundStaticJoinRequest,
        split: &CheckedContactSplit,
        actual: MovementStep,
        prepared: Option<&CheckedGroundHorizon>,
        allowed: impl Fn(&[Vec3]) -> bool,
    ) -> bool {
        if !request.maximum_step.is_finite()
            || request.current.point.distance(split.contact) > request.maximum_step
            || !self.split_successor_current(split, request, prepared)
            || request.current.point != split.short.next
            || actual.next != split.contact
            || !self.checked_contact_scope_current(split, request)
            || !self.strictly_clear_ground_step(request.current, actual.next)
            || !split.assets.current()
        {
            return false;
        }
        let Some(route) = lock_recover(&self.route).as_ref().cloned() else {
            return false;
        };
        if route.revision != split.revision
            || route.index != split.index
            || route.last_position != request.current.point
            || route.points.get(split.index) != Some(&split.contact)
            || route.points.get(split.index + 1)
                != split.successor.is_none().then_some(&split.onward)
            || !route.matches(request.current, request.destination)
        {
            return false;
        }
        let mut probe = self.isolated_probe(request.maximum_step);
        probe.capture_exact_assets = true;
        *lock_recover(&probe.route) = Some(route);
        let Ok(Some(exact)) = probe.next_step_with_3d_arrival(
            request.current,
            request.destination,
            request.acceptable_range,
            LocomotionMode::Ground,
            request.use_3d_arrival,
        ) else {
            return false;
        };
        if exact.next != split.contact
            || !probe.strictly_clear_ground_step(request.current, exact.next)
        {
            return false;
        }
        let Some(a) = lock_recover(&probe.geometry)
            .as_ref()
            .and_then(|e| e.exact_assets.as_ref())
            .cloned()
        else {
            return false;
        };
        let mut assets = split.assets.clone();
        if !assets.include_current_survey(&a) {
            return false;
        }
        let pose = WorldPosition {
            point: split.contact,
            ..request.current
        };
        if split.successor.is_some() {
            let Some(p) = prepared else {
                return false;
            };
            probe.install_checked_horizon_route(p.segment.clone(), split.contact);
        }
        let Ok(Some(next)) = probe.next_step_with_3d_arrival(
            pose,
            request.destination,
            request.acceptable_range,
            LocomotionMode::Ground,
            request.use_3d_arrival,
        ) else {
            return false;
        };
        let Some(a) = lock_recover(&probe.geometry)
            .as_ref()
            .and_then(|e| e.exact_assets.as_ref())
            .cloned()
        else {
            return false;
        };
        next.remaining_target == split.onward
            && probe.strictly_clear_ground_step(pose, next.next)
            && assets.include_current_survey(&a)
            && assets.current()
            && allowed(&[request.current.point, split.contact, next.next])
    }
    pub fn rolling_ground_step_matches(
        &self,
        evidence: &RollingGroundContinuation,
        context: GroundPreviewContext,
        current: WorldPosition,
        destination: Vec3,
        next: Vec3,
    ) -> bool {
        Weak::ptr_eq(&evidence.scope, &Arc::downgrade(&self.route))
            && evidence.request.context.matches(context)
            && evidence.request.current == current
            && evidence.request.destination == destination
            && evidence.next == next
            && lock_recover(&self.route).as_ref().is_some_and(|route| {
                route.revision == evidence.revision
                    && route.destination == destination
                    && route.map == current.map
            })
            && self.strictly_clear_ground_step(current, next)
    }

    fn preview_current_prefix_with_join_trace(
        &self,
        request: GroundPreviewRequest,
        destination: Vec3,
        join: Option<GroundStaticJoinRequest>,
    ) -> (
        Result<GroundPreviewMeasurement, GroundRoutePreviewFailure>,
        Option<GroundStaticJoinEvidence>,
        Option<RollingGroundContinuation>,
    ) {
        let Some(route) = lock_recover(&self.route)
            .as_ref()
            .filter(|route| route.matches(request.current, destination))
            .cloned()
        else {
            return (Err(NavigationError::RouteCursorMissing.into()), None, None);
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
                max_steps: None,
                measure_room: false,
                exit_steps: None,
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
        let continuation = evidence.as_ref().and_then(|join| {
            let next = trace.first?;
            (trace.all_positive
                && trace.count > 0
                && request.current.point.distance(next) >= LOCAL_CONNECTOR_END_RANGE)
                .then(|| RollingGroundContinuation {
                    scope: Arc::downgrade(&self.route),
                    request: join.request,
                    revision,
                    next,
                })
        });
        (measured, evidence, continuation)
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
        within_route_planning_budget(cancelled, |batch_cancelled| {
            if !self.static_segment_still_blocked(evidence.segment, request.maximum_step) {
                return Ok(None);
            }
            let required = evidence.ahead + 18;
            let preferred = required.max(STATIC_JOIN_PREFERRED_STEPS);
            let optional_expired = additional_optional_cutoff;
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
                        optional_expired()
                    } else {
                        comparing && optional_expired()
                    }
                };
                let Some((checked_segments, checked_end, arrived, _)) = self
                    .prove_static_join_prefix(
                        &plan,
                        request,
                        StaticJoinProofLimits {
                            allow_connector_end: false,
                            require_clear: false,
                            required,
                            preferred,
                            cancelled: batch_cancelled,
                            optional_cutoff: &optional_cutoff,
                        },
                        &allowed,
                    )
                else {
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

    /// Extract at most ten yards of positive, risk-approved feet geometry
    /// from an ordinary global hint. No long tail is executable. Retain the
    /// exact proof cursor for continuation rather than searching the route
    /// for an approximate point on another floor or branch.
    pub fn checked_ground_horizon(
        &self,
        hint: &PlannedRoute,
        request: GroundStaticJoinRequest,
        cancelled: &(dyn Fn() -> bool + Sync),
        allowed: impl Fn(WorldPosition, Vec3) -> bool,
    ) -> Option<CheckedGroundHorizon> {
        self.checked_ground_horizon_observed(
            hint,
            request,
            cancelled,
            allowed,
            &mut GroundHorizonDiagnostic::default(),
        )
    }

    /// Remove only a redundant short initial reverse seed from an already
    /// positive partial. The direct edge and unchanged remainder must replay
    /// exactly with strict Clear evidence. Failure leaves the incumbent intact.
    pub fn checked_horizon_without_reverse_seed(
        &self,
        proof: &CheckedGroundHorizon,
        request: GroundStaticJoinRequest,
        cancelled: &(dyn Fn() -> bool + Sync),
        allowed: impl Fn(WorldPosition, Vec3) -> bool,
    ) -> Option<CheckedGroundHorizon> {
        let segment = &proof.segment;
        let [origin, seed, forward, ..] = segment.points.as_slice() else {
            return None;
        };
        let a = [seed.x - origin.x, seed.y - origin.y];
        let b = [forward.x - seed.x, forward.y - seed.y];
        let chord = origin.distance(*forward);
        if cancelled()
            || !segment.replan_at_end
            || segment.connector_prefix_len != segment.points.len()
            || *origin != request.current.point
            || origin.distance(*seed) >= 0.2
            || seed.distance(*forward) <= origin.distance(*seed)
            || a[0] * b[0] + a[1] * b[1] >= 0.
            || chord <= 0.2
            || chord > request.maximum_step.min(0.7)
        {
            return None;
        }
        let mut shortened = segment.clone();
        shortened.points.remove(1);
        shortened.surfaces.remove(1);
        shortened.connector_prefix_len = shortened.points.len();
        let mut verified = self.checked_ground_horizon(&shortened, request, cancelled, allowed)?;
        if cancelled()
            || verified.segment.points != shortened.points
            || verified.segment.surfaces != shortened.surfaces
            || verified.endpoint != proof.endpoint
            || !verified.segment.replan_at_end
        {
            return None;
        }
        verified.full_hint_cost = proof.full_hint_cost;
        verified.continuation_hint = None;
        verified.prepared = None;
        Some(verified)
    }

    pub fn checked_ground_horizon_observed(
        &self,
        hint: &PlannedRoute,
        request: GroundStaticJoinRequest,
        cancelled: &(dyn Fn() -> bool + Sync),
        allowed: impl Fn(WorldPosition, Vec3) -> bool,
        diagnostic: &mut GroundHorizonDiagnostic,
    ) -> Option<CheckedGroundHorizon> {
        self.checked_ground_horizon_observed_inner(
            hint, request, cancelled, allowed, diagnostic, false,
        )
    }

    fn checked_ground_horizon_observed_inner(
        &self,
        hint: &PlannedRoute,
        request: GroundStaticJoinRequest,
        cancelled: &(dyn Fn() -> bool + Sync),
        allowed: impl Fn(WorldPosition, Vec3) -> bool,
        diagnostic: &mut GroundHorizonDiagnostic,
        retain_support: bool,
    ) -> Option<CheckedGroundHorizon> {
        *diagnostic = GroundHorizonDiagnostic::default();
        if hint.integrity_issue().is_some() {
            diagnostic.stage = GroundHorizonStage::Integrity;
            diagnostic.step_reason = hint.integrity_issue();
            return None;
        }
        if hint.map != request.current.map
            || hint.destination != request.destination
            || !request.maximum_step.is_finite()
            || request.maximum_step <= 0.
        {
            return None;
        }
        diagnostic.stage = GroundHorizonStage::HintMeasurement;
        let full_hint_cost = hint
            .measurements(request.current)?
            .planned_polyline
            .three_d_yards;
        let maximum_step = request.maximum_step.min(0.7);
        let steps = (10.0 / maximum_step).floor().min(48.) as usize;
        diagnostic.stage = GroundHorizonStage::PositivePrefix;
        let mut exact_support = ExactGroundSupportChain::new();
        let mut exact_assets = Vec::new();
        let (segments, mut endpoint, arrived, next_index) = self
            .prove_static_join_prefix_observed(
                hint,
                GroundStaticJoinRequest {
                    maximum_step,
                    ..request
                },
                StaticJoinProofLimits {
                    allow_connector_end: true,
                    require_clear: true,
                    required: 1,
                    preferred: steps,
                    cancelled,
                    optional_cutoff: &|_| false,
                },
                &|_, step| step.is_none_or(|(from, to)| allowed(from, to)),
                &mut None,
                StaticJoinCapture {
                    diagnostic: Some(diagnostic),
                    support: Some(&mut exact_support),
                    assets: Some(&mut exact_assets),
                },
            )?;
        diagnostic.stage = GroundHorizonStage::Arc;
        let arc: f32 = segments
            .iter()
            .map(|(from, to)| from.point.distance(*to))
            .sum();
        diagnostic.checked_steps = segments.len();
        diagnostic.positive_arc_yards = arc;
        diagnostic.positive_endpoint = Some(endpoint.point);
        if !arc.is_finite() || arc <= 0. || arc > 10. || cancelled() {
            return None;
        }
        diagnostic.stage = GroundHorizonStage::SurfaceAssembly;
        let mut segment = self
            .checked_connector_segments(
                request.current,
                request.destination,
                segments.clone(),
                hint,
                cancelled,
            )
            .or_else(|| {
                self.checked_connector_support_fallback(
                    GroundStaticJoinRequest {
                        maximum_step,
                        ..request
                    },
                    &segments,
                    &exact_support,
                    cancelled,
                    &allowed,
                )
            })
            .or_else(|| {
                // A supported operational origin can sit off the raw mesh
                // edge, so its route metadata may be unavailable even when
                // the exact feet proof is positive. Never invent a polygon or
                // widen the ordinary connector metadata rule. Accept only
                // missing origin metadata, all later ground surfaces present,
                // and a fresh exact replay on the actual executable shape.
                let points: Vec<_> = std::iter::once(request.current.point)
                    .chain(segments.iter().map(|(_, to)| *to))
                    .collect();
                let samples: Vec<_> = points.iter().map(|p| [p.x, p.y, p.z]).collect();
                let surfaces = self
                    .navigation
                    .as_ref()?
                    .route_surfaces_cancellable(request.current.map, &samples, cancelled)
                    .ok()?;
                diagnostic.missing_surfaces = surfaces
                    .iter()
                    .enumerate()
                    .filter_map(|(i, s)| {
                        s.is_none_or(|s| s.kind != crate::detour::SurfaceKind::Ground)
                            .then_some(i)
                    })
                    .collect();
                if cancelled() {
                    diagnostic.stage = GroundHorizonStage::Cancelled;
                    return None;
                }
                if !surfaces.first().is_some_and(Option::is_none) {
                    diagnostic.stage = if diagnostic.missing_surfaces.iter().any(|&index| index > 0)
                    {
                        GroundHorizonStage::LaterSurface
                    } else {
                        GroundHorizonStage::OriginSurface
                    };
                    return None;
                }
                if !surfaces.iter().skip(1).all(|surface| {
                    surface
                        .is_some_and(|surface| surface.kind == crate::detour::SurfaceKind::Ground)
                }) {
                    diagnostic.stage = GroundHorizonStage::LaterSurface;
                    return None;
                }
                let mut segment =
                    planned_route(request.current.map, request.destination, points, surfaces)
                        .ok()?;
                segment.connector_prefix_len = segment.points.len();
                segment.replan_at_end = !arrived;
                diagnostic.stage = GroundHorizonStage::SurfaceReplay;
                let (rechecked, _, _, _) = self.prove_static_join_prefix(
                    &segment,
                    GroundStaticJoinRequest {
                        maximum_step,
                        ..request
                    },
                    StaticJoinProofLimits {
                        allow_connector_end: true,
                        require_clear: true,
                        required: segments.len(),
                        preferred: segments.len(),
                        cancelled,
                        optional_cutoff: &|_| false,
                    },
                    &|_, step| step.is_none_or(|(from, to)| allowed(from, to)),
                )?;
                (!cancelled() && rechecked == segments).then_some(segment)
            })?;
        segment.connector_prefix_len = segment.points.len();
        segment.replan_at_end = !arrived;
        segment.corridor = hint.corridor.clone();
        segment.independent_legs = hint.independent_legs.clone();
        segment.pending_suffix = hint.pending_suffix.clone();
        let build_tail = |segment: &PlannedRoute,
                          endpoint: WorldPosition,
                          arrived: bool,
                          next_index: usize|
         -> Option<Option<PlannedRoute>> {
            let exhausted_partial = hint.replan_at_end
                && next_index + 1 == hint.points.len()
                && hint.points.last().is_some_and(|last| {
                    endpoint.point.distance(*last) <= LOCAL_CONNECTOR_END_RANGE
                });
            Some(if arrived || exhausted_partial {
                None
            } else {
                let seam_surface = *segment.surfaces.last()?;
                let mut start_index = next_index;
                // Only omit the actual coincident point, never a nearby but
                // distinct raw waypoint on the other side of an obstacle.
                if hint.points.get(start_index) == Some(&endpoint.point) {
                    start_index += 1;
                }
                let points: Vec<_> = std::iter::once(endpoint.point)
                    .chain(hint.points.get(start_index..)?.iter().copied())
                    .collect();
                let surfaces: Vec<_> = std::iter::once(seam_surface)
                    .chain(hint.surfaces.get(start_index..)?.iter().copied())
                    .collect();
                let mut tail = planned_route(hint.map, hint.destination, points, surfaces).ok()?;
                tail.replan_at_end = hint.replan_at_end;
                tail.corridor = hint.corridor.clone();
                tail.independent_legs = hint.independent_legs.clone();
                tail.pending_suffix = hint.pending_suffix.clone();
                if hint.connector_prefix_len > start_index {
                    tail.connector_prefix_len =
                        (hint.connector_prefix_len - start_index + 1).min(tail.points.len());
                }
                (tail.points.len() > 1 && tail.integrity_issue().is_none()).then_some(tail)
            })
        };
        diagnostic.stage = GroundHorizonStage::Tail;
        let mut continuation_hint = build_tail(&segment, endpoint, arrived, next_index)?;
        if segment.integrity_issue().is_some() {
            diagnostic.stage = GroundHorizonStage::Integrity;
            return None;
        }
        if !RouteCursor::tracks_connector(&segment) {
            diagnostic.stage = GroundHorizonStage::Trackability;
            // The entire raw hint and its exact Clear step chain already
            // passed proof/metadata/integrity. A fold in the later prefix
            // can make the cursor projection ambiguous. Keep the longest
            // shorter trackable prefix, with its original source cursor
            // index, and replay the exact executable sequence before use.
            let mut replacement = None;
            for length in (1..segments.len()).rev() {
                if cancelled() {
                    diagnostic.stage = GroundHorizonStage::Cancelled;
                    return None;
                }
                let Some(source_index) =
                    diagnostic.cursor_indices.get(length - 1).copied().flatten()
                else {
                    continue;
                };
                let mut shorter = segment.clone();
                shorter.points.truncate(length + 1);
                shorter.surfaces.truncate(length + 1);
                shorter.connector_prefix_len = shorter.points.len();
                shorter.replan_at_end = true;
                if shorter.integrity_issue().is_some() || !RouteCursor::tracks_connector(&shorter) {
                    continue;
                }
                let mut shortened_assets = Vec::new();
                let mut shortened_support = ExactGroundSupportChain::new();
                let Some((rechecked, checked_end, _, _)) = self.prove_static_join_prefix_observed(
                    &shorter,
                    GroundStaticJoinRequest {
                        maximum_step,
                        ..request
                    },
                    StaticJoinProofLimits {
                        allow_connector_end: true,
                        require_clear: true,
                        required: length,
                        preferred: length,
                        cancelled,
                        optional_cutoff: &|_| false,
                    },
                    &|_, step| step.is_none_or(|(from, to)| allowed(from, to)),
                    &mut None,
                    StaticJoinCapture {
                        assets: Some(&mut shortened_assets),
                        support: Some(&mut shortened_support),
                        ..Default::default()
                    },
                ) else {
                    continue;
                };
                if shortened_assets.len() != length
                    || rechecked != segments[..length]
                    || cancelled()
                {
                    continue;
                }
                let shorter_arc = rechecked
                    .iter()
                    .map(|(from, to)| from.point.distance(*to))
                    .sum::<f32>();
                if !shorter_arc.is_finite() || shorter_arc <= 0. || shorter_arc > 10. {
                    continue;
                }
                let Some(tail) = build_tail(&shorter, checked_end, false, source_index) else {
                    continue;
                };
                replacement = Some((
                    shorter,
                    checked_end,
                    tail,
                    length,
                    shorter_arc,
                    shortened_assets,
                    shortened_support,
                ));
                break;
            }
            let (
                shorter,
                checked_end,
                tail,
                length,
                shorter_arc,
                shortened_assets,
                shortened_support,
            ) = replacement?;
            exact_support = shortened_support;
            exact_assets.truncate(length);
            exact_assets.extend(shortened_assets);
            diagnostic.shortened_from_steps = Some(segments.len());
            diagnostic.checked_steps = length;
            diagnostic.positive_arc_yards = shorter_arc;
            diagnostic.positive_endpoint = Some(checked_end.point);
            segment = shorter;
            endpoint = checked_end;
            continuation_hint = tail;
        }
        if cancelled() {
            diagnostic.stage = GroundHorizonStage::Cancelled;
            return None;
        }
        let mut assets = VisionAssetEvidence {
            origin_surface: None,
            assets: Default::default(),
        };
        if exact_assets.len() < segment.points.len().saturating_sub(1)
            || !exact_assets
                .into_iter()
                .all(|leg| assets.collect(leg.assets))
            || !assets.current()
            || cancelled()
        {
            return None;
        }
        let directed_support =
            (segment.corridor.is_some() || retain_support).then(|| Arc::from(exact_support));
        diagnostic.stage = GroundHorizonStage::Accepted;
        Some(CheckedGroundHorizon {
            generation: Arc::new(()),
            prepared: None,
            segment,
            endpoint,
            continuation_hint,
            full_hint_cost,
            assets,
            observation: Box::new(GroundProofObservation {
                request,
                directed_support,
                directed_admission: None,
                body_avoidance: None,
                negative: diagnostic
                    .observed_negative
                    .clone()
                    .filter(|negative| negative.matches(request, endpoint)),
                supported_prefix_blocker: diagnostic
                    .supported_prefix_blocker
                    .clone()
                    .filter(|blocker| blocker.matches(request, endpoint)),
            }),
        })
    }

    /// Rebase a prepared horizon only over the existing connector arrival
    /// tolerance and the same proven start surface. The actual new first leg
    /// must pass full positive geometry again; nothing extrapolates a
    /// predicted seam into movement authority.
    pub fn rebase_checked_ground_horizon(
        &self,
        horizon: &mut CheckedGroundHorizon,
        actual: WorldPosition,
    ) -> bool {
        if !horizon.assets.current()
            || horizon
                .observation
                .body_avoidance
                .as_ref()
                .is_some_and(|p| {
                    !p.assets.current()
                        || !same_ground_candidate_request(p.request, horizon.observation.request)
                })
        {
            return false;
        }
        let segment = &mut horizon.segment;
        if actual.map != segment.map || !actual.point.is_finite() {
            return false;
        }
        let Some((&expected, &next)) = segment.points.first().zip(segment.points.get(1)) else {
            return false;
        };
        if actual.point.distance(expected) > LOCAL_CONNECTOR_END_RANGE {
            return false;
        }
        let Some(navigation) = self.navigation.as_ref() else {
            return false;
        };
        if !navigation.checked_route_assets_current(segment.map, &segment.points, &segment.surfaces)
        {
            return false;
        }
        // The old installed cursor's latest step evidence describes the
        // incoming leg, not this new outgoing leg. Recheck the exact seam
        // segment in a separate probe, without overwriting live evidence.
        let mut probe = self.isolated_probe(actual.point.distance(next));
        probe.capture_exact_assets = true;
        if probe
            .validate_local_geometry(
                navigation,
                actual,
                MovementStep {
                    next,
                    ground_heights: None,
                    remaining: actual.point.distance(next),
                    remaining_basis: RouteDistanceBasis::ThreeD,
                    remaining_target: next,
                },
            )
            .is_err()
            || !probe.positively_checked_ground_step(actual, next)
            || !lock_recover(&probe.geometry)
                .as_ref()
                .is_some_and(|evidence| evidence.static_clearance == Some(StaticClearance::Clear))
        {
            return false;
        }
        let Some(first_assets) = lock_recover(&probe.geometry)
            .as_ref()
            .and_then(|evidence| evidence.exact_assets.clone())
        else {
            return false;
        };
        // A corrected actual origin may touch an additional tile or model.
        // Merge only the assets of its independently re-proved first leg.
        let mut assets = horizon.assets.clone();
        if !assets.collect(first_assets.assets) || !assets.current() {
            return false;
        }
        if actual.point != expected {
            let Some(surface) = segment.surfaces.first().copied().flatten() else {
                return false;
            };
            let Some(height) = self.navigation.as_ref().and_then(|navigation| {
                navigation.height_on_route_surface(
                    surface,
                    [actual.point.x, actual.point.y, actual.point.z],
                )
            }) else {
                return false;
            };
            if (height - actual.point.z).abs() > crate::vmap::FLOOR_MATCH_YARDS {
                return false;
            }
            segment.points[0] = actual.point;
            segment.surfaces[0] = Some(RouteSurface { height, ..surface });
        }
        let valid = assets.current()
            && horizon
                .observation
                .body_avoidance
                .as_ref()
                .is_none_or(|p| p.assets.current())
            && navigation.checked_route_assets_current(
                segment.map,
                &segment.points,
                &segment.surfaces,
            )
            && segment.integrity_issue().is_none()
            && RouteCursor::tracks_connector(segment)
            && segment
                .measurements(actual)
                .is_some_and(|measurement| measurement.planned_polyline.three_d_yards <= 10.);
        if valid {
            horizon.assets = assets;
            horizon.observation.request.current = actual;
            if let Some(support) = horizon.observation.directed_support.as_mut()
                && let Some(first) = Arc::make_mut(support).first_mut()
            {
                *first = lock_recover(&probe.geometry).as_ref().and_then(|geometry| {
                    let probes = geometry.probes.clone()?;
                    let surfaces = geometry
                        .sample
                        .as_ref()?
                        .exact_surfaces
                        .iter()
                        .copied()
                        .collect::<Option<Vec<_>>>()?;
                    (probes.len() == surfaces.len())
                        .then_some(ExactGroundStepSupport { probes, surfaces })
                });
            }
        }
        valid
    }

    // Called only from the existing observed checked-worker failure
    // branch. Never change the full GeometryEvidence or its rejection.
    fn capture_supported_prefix_blocker(
        &self,
        request: GroundStaticJoinRequest,
        from: WorldPosition,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Option<SupportedPrefixBlocker> {
        if stop() || request.current.map != from.map {
            return None;
        }
        let evidence = lock_recover(&self.geometry).clone()?;
        let supported = evidence.supported_prefix_shape(from)?;
        let full_assets = evidence
            .exact_assets
            .as_ref()
            .filter(|assets| assets.current())?;
        let probes = evidence.probes.as_ref()?;
        let sample = evidence.sample.as_ref()?;
        let full_tiles = sample
            .points
            .iter()
            .map(|p| p.tile)
            .collect::<Option<Vec<_>>>()?;
        let support = sample.exact_surfaces[..supported]
            .iter()
            .copied()
            .collect::<Option<Vec<_>>>()?;
        let [x, y, z] = *probes.last()?;
        let attempted_to = Vec3::new(x, y, z);
        let [x, y, z] = probes[supported - 1];
        let prefix_to = Vec3::new(x, y, z);
        if prefix_to == attempted_to || stop() {
            return None;
        }
        let nav = self.navigation.as_ref()?;
        if !nav.exact_ground_support_current(from.map, &probes[..supported], &support, &|| stop()) {
            return None;
        }
        // Reuse the ordinary checked shorter chord and its independent
        // asset token. This only queries a supported chord, never recurses
        // into this worker failure hook and never changes the installed route.
        let mut probe = self.isolated_probe(request.maximum_step);
        probe.capture_exact_assets = true;
        let result = probe.validate_local_geometry(
            nav,
            from,
            MovementStep {
                next: prefix_to,
                ground_heights: None,
                remaining: 0.,
                remaining_basis: RouteDistanceBasis::ThreeD,
                remaining_target: prefix_to,
            },
        );
        if stop()
            || result != Err(NavigationError::LocalGeometryBlocked)
            || probe.current_static_obstruction_segment(from) != Some((from, prefix_to))
        {
            return None;
        }
        let mut assets = lock_recover(&probe.geometry)
            .as_ref()?
            .exact_assets
            .clone()?;
        let agent = nav.ground_agent(from.map, &probes[..supported])?;
        // Independently witness the actual WMO-supported floor throughout
        // the captured prefix. No terrain-height substitution or position snap.
        let mut floors = Vec::with_capacity(supported);
        let used = {
            let mut floor_cache = lock_recover(&self.floors);
            let (result, used) = floor_cache.with_asset_evidence(|cache| {
                let mut previous = None;
                for &[x, y, z] in &probes[..supported] {
                    if stop() {
                        return None;
                    }
                    let point = Vec3::new(x, y, z);
                    let h =
                        cache.verified_support_height(&self.vmaps_dir, from.map, point, agent)?;
                    if !h.is_finite() || (h - z).abs() > crate::vmap::FLOOR_MATCH_YARDS {
                        return None;
                    }
                    let foot = Vec3::new(x, y, h);
                    if previous.is_some_and(|prev| !agent.supports_grade(prev, foot)) {
                        return None;
                    }
                    previous = Some(foot);
                    floors.push(h);
                }
                Some(())
            });
            result?;
            used
        };
        if stop()
            || !assets.collect(used)
            || !assets.collect(
                full_assets
                    .assets
                    .iter()
                    .map(|(path, id)| (path.clone(), *id)),
            )
            || !full_assets.current()
            || !assets.current()
            || !nav
                .exact_ground_support_current(from.map, &probes[..supported], &support, &|| stop())
            || stop()
        {
            return None;
        }
        Some(SupportedPrefixBlocker {
            request,
            from,
            attempted_to,
            prefix_to,
            full_probes: probes.clone(),
            full_tiles,
            support,
            floors,
            assets,
        })
    }

    /// Re-establish the original rejected unsupported chord and the exact
    /// independent shorter body obstruction under current assets. No route
    /// permission, scope promotion, or alteration of the ordinary rejection.
    pub fn revalidate_supported_prefix_blocker(
        &self,
        request: GroundStaticJoinRequest,
        terminal: WorldPosition,
        blocker: &SupportedPrefixBlocker,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> bool {
        if stop() || !blocker.matches(request, terminal) {
            return false;
        }
        let Some(nav) = self.navigation.as_ref() else {
            return false;
        };
        let mut probe = self.isolated_probe(request.maximum_step);
        probe.capture_exact_assets = true;
        if probe.validate_local_geometry(
            nav,
            terminal,
            MovementStep {
                next: blocker.attempted_to,
                ground_heights: None,
                remaining: 0.,
                remaining_basis: RouteDistanceBasis::ThreeD,
                remaining_target: blocker.attempted_to,
            },
        ) != Err(NavigationError::LocalGeometryBlocked)
            || probe.local_geometry_failure(terminal)
                != Some(LocalGeometryFailureKind::GroundSupport)
            || stop()
        {
            return false;
        }
        let Some(fresh) = probe.capture_supported_prefix_blocker(request, terminal, stop) else {
            return false;
        };
        fresh.from == blocker.from
            && fresh.attempted_to == blocker.attempted_to
            && fresh.prefix_to == blocker.prefix_to
            && fresh.full_probes == blocker.full_probes
            && fresh.full_tiles == blocker.full_tiles
            && fresh.support == blocker.support
            && fresh.floors == blocker.floors
            && fresh.assets == blocker.assets
            && blocker.assets.current()
            && !stop()
    }

    /// Narrow current proof check for an already observed arrival or exact
    /// static/separating terminal. No new route search. The caller's original
    /// worker cancellation, exact scope and lane adoption remain authoritative.
    pub fn revalidate_candidate_continuation(
        &self,
        request: GroundStaticJoinRequest,
        first: &mut CheckedGroundHorizon,
        expected: GroundObservedContinuation,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> bool {
        if stop()
            || !matches!(
                expected,
                GroundObservedContinuation::Arrived | GroundObservedContinuation::KnownNegative(_)
            )
            || GroundCandidateObservation::from_checked(request, Some(first), None, false)
                .continuation
                != expected
            || !self.rebase_checked_ground_horizon(first, request.current)
            || stop()
        {
            return false;
        }
        if !self.candidate_continuation_assets_current(request, first, expected) || stop() {
            return false;
        }
        if let GroundObservedContinuation::KnownNegative(key) = expected {
            let mut leg = &*first;
            for _ in 0..3 {
                if let Some(next) = leg.prepared.as_deref() {
                    leg = next;
                } else {
                    break;
                }
            }
            let Some(negative) = leg.observation.negative.as_ref().filter(|negative| {
                negative.key == key
                    && negative.matches(request, leg.endpoint)
                    && negative.assets.current()
            }) else {
                return false;
            };
            let Some(nav) = self.navigation.as_ref() else {
                return false;
            };
            let mut probe = self.isolated_probe(negative.request.maximum_step);
            probe.capture_exact_assets = true;
            let outcome = probe.validate_local_geometry(
                nav,
                key.from,
                MovementStep {
                    next: key.to,
                    ground_heights: None,
                    remaining: 0.,
                    remaining_basis: RouteDistanceBasis::ThreeD,
                    remaining_target: key.to,
                },
            );
            if stop() {
                return false;
            }
            let exact = match key.kind {
                GroundKnownNegativeKind::StaticBlocked => {
                    outcome == Err(NavigationError::LocalGeometryBlocked)
                        && probe.current_static_obstruction_segment(key.from)
                            == Some((key.from, key.to))
                }
                GroundKnownNegativeKind::LoadedSupportHole => {
                    outcome == Err(NavigationError::LocalGeometryBlocked)
                        && lock_recover(&probe.geometry)
                            .as_ref()
                            .and_then(|e| e.loaded_support_hole(key.from))
                            .is_some_and(|(to, pair)| {
                                to == key.to && Some(pair) == negative.hole_support
                            })
                }
                GroundKnownNegativeKind::SeparationOnly => {
                    outcome.is_ok()
                        && probe.positively_checked_ground_step(key.from, key.to)
                        && lock_recover(&probe.geometry).as_ref().is_some_and(|e| {
                            e.static_clearance == Some(StaticClearance::Separating)
                        })
                }
            };
            if !exact
                || !lock_recover(&probe.geometry)
                    .as_ref()
                    .and_then(|e| e.exact_assets.as_ref())
                    .is_some_and(|assets| assets == &negative.assets && assets.current())
            {
                return false;
            }
        }
        !stop() && self.candidate_continuation_assets_current(request, first, expected)
    }

    /// Recheck captured tokens only, after independently validating both
    /// candidates. This does not grant movement authority or query geometry.
    pub fn candidate_continuation_assets_current(
        &self,
        request: GroundStaticJoinRequest,
        first: &CheckedGroundHorizon,
        expected: GroundObservedContinuation,
    ) -> bool {
        if GroundCandidateObservation::from_checked(request, Some(first), None, false).continuation
            != expected
        {
            return false;
        }
        let mut leg = first;
        for _ in 0..4 {
            if !leg.captured_assets_current() {
                return false;
            }
            if let Some(next) = leg.prepared.as_deref() {
                leg = next;
            } else {
                return match expected {
                    GroundObservedContinuation::Arrived
                    | GroundObservedContinuation::PositiveTail => true,
                    GroundObservedContinuation::KnownNegative(key) => {
                        leg.observation.negative.as_ref().is_some_and(|negative| {
                            negative.key == key
                                && negative.matches(request, leg.endpoint)
                                && negative.assets.current()
                        })
                    }
                    _ => false,
                };
            }
        }
        false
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
                allow_connector_end: false,
                require_clear: false,
                required: steps,
                preferred: steps,
                cancelled,
                optional_cutoff: &|_| false,
            },
            &|_, step| step.is_none_or(|(from, next)| allowed(from, next)),
        )
        .is_some()
    }

    /// Try the existing bounded lateral probes and the local connector around
    /// one positively witnessed blocked ordinary route. Engine policy remains
    /// in the callbacks; geometry and finite work bounds belong here.
    pub fn plan_local_bypass(
        &self,
        blocked: &BlockedGroundCandidate,
        cancelled: &(dyn Fn() -> bool + Sync),
        allow_step: impl Fn(WorldPosition, Vec3) -> bool,
        allow_route: impl Fn(&PlannedRoute) -> bool,
    ) -> Result<Option<CheckedLocalBypass>, NavigationError> {
        self.plan_local_bypass_admitted(blocked, cancelled, allow_step, allow_route, |_| true)
    }

    /// Base safety is separate from complete executable candidate policy.
    /// Rejected positive alternatives do not terminate the bounded search.
    pub fn plan_local_bypass_admitted(
        &self,
        blocked: &BlockedGroundCandidate,
        cancelled: &(dyn Fn() -> bool + Sync),
        allow_step: impl Fn(WorldPosition, Vec3) -> bool,
        allow_route: impl Fn(&PlannedRoute) -> bool,
        admit_candidate: impl Fn(&PlannedRoute) -> bool,
    ) -> Result<Option<CheckedLocalBypass>, NavigationError> {
        self.plan_local_bypass_admitted_profile(
            blocked,
            LocalConnectorSearchProfile::Legacy,
            cancelled,
            allow_step,
            allow_route,
            admit_candidate,
        )
    }

    /// Existing positive static bypass, from an exact checked future seam.
    /// Expanded finite probe profile is scoped to zero-positive static proof;
    /// the caller retains the exact walking task and cancellation scope.
    pub fn plan_ahead_static_bypass_admitted(
        &self,
        blocked: &BlockedGroundCandidate,
        cancelled: &(dyn Fn() -> bool + Sync),
        allow_step: impl Fn(WorldPosition, Vec3) -> bool,
        allow_route: impl Fn(&PlannedRoute) -> bool,
        admit_candidate: impl Fn(&PlannedRoute) -> bool,
    ) -> Result<Option<CheckedLocalBypass>, NavigationError> {
        if !blocked.failure.static_obstruction
            || blocked
                .failure
                .measurement
                .is_none_or(|m| m.checked_steps != 0 || m.checked_arc_yards != 0.)
            || blocked
                .failure
                .segment
                .is_none_or(|(from, _)| from != blocked.request.current)
        {
            return Ok(None);
        }
        self.plan_local_bypass_admitted_profile(
            blocked,
            LocalConnectorSearchProfile::AheadExactStatic,
            cancelled,
            allow_step,
            allow_route,
            admit_candidate,
        )
    }

    fn plan_local_bypass_admitted_profile(
        &self,
        blocked: &BlockedGroundCandidate,
        profile: LocalConnectorSearchProfile,
        cancelled: &(dyn Fn() -> bool + Sync),
        allow_step: impl Fn(WorldPosition, Vec3) -> bool,
        allow_route: impl Fn(&PlannedRoute) -> bool,
        admit_candidate: impl Fn(&PlannedRoute) -> bool,
    ) -> Result<Option<CheckedLocalBypass>, NavigationError> {
        const BYPASS_OFFSETS: [(f32, f32); 8] = [
            (6., 4.),
            (6., 6.),
            (6., 8.),
            (0., 18.),
            (0., 6.),
            (6., 12.),
            (12., 6.),
            (12., 30.),
        ];
        let work = PlanningWork::default();
        let interruption = || {
            if cancelled() {
                Err(NavigationError::RoutePlanningCancelled)
            } else if !work.take_checkpoint() {
                Err(NavigationError::RetryExhausted)
            } else {
                Ok(())
            }
        };
        interruption()?;
        let request = blocked.request;
        let Some(segment) = blocked.failure.segment else {
            return Ok(None);
        };
        if !Weak::ptr_eq(&blocked.scope, &Arc::downgrade(&self.route))
            || !blocked.failure.static_obstruction
        {
            return Ok(None);
        }
        let valid = allow_route(&blocked.base)
            && self.static_segment_still_blocked(segment, request.maximum_step);
        interruption()?;
        if !valid {
            return Ok(None);
        }
        // Only final positive candidates enter this bounded exact-identity
        // cache; no full horizon checks on arbitrary explored grid nodes.
        let candidate_results = std::cell::RefCell::new(Vec::<(PlannedRoute, bool)>::new());
        let best_candidate = std::cell::RefCell::new(
            None::<(crate::route::GroundCandidateScore, CheckedLocalBypass)>,
        );
        let mut tie_index = 0_usize;
        let record_candidate = |candidate: CheckedLocalBypass, tie: usize| -> bool {
            let score = crate::route::GroundCandidateScore::from_points(
                candidate.plan.points(),
                request.current.point,
                request.destination,
                candidate.plan.requires_replan_at_end(),
                false,
                false,
                tie,
            );
            let strong = score.is_strong_forward();
            let mut slot = best_candidate.borrow_mut();
            if slot
                .as_ref()
                .is_none_or(|(best_score, _)| score.is_better_than(best_score))
            {
                *slot = Some((score, candidate));
            }
            strong
        };
        let admit = |plan: &PlannedRoute| {
            const MAX_ADMISSION_CANDIDATES: usize = 12;
            if interruption().is_err() {
                return false;
            }
            if let Some((_, accepted)) = candidate_results
                .borrow()
                .iter()
                .find(|(prior, _)| prior.same_admission_candidate(plan))
            {
                return *accepted;
            }
            if candidate_results.borrow().len() >= MAX_ADMISSION_CANDIDATES {
                return false;
            }
            let accepted = plan.integrity_issue().is_none()
                && allow_route(plan)
                && admit_candidate(plan)
                && interruption().is_ok();
            candidate_results
                .borrow_mut()
                .push((plan.clone(), accepted));
            accepted
        };
        // A blocker several yards ahead does not erase the positive route
        // leading to it. Return only the existing checked step chain, and
        // replan at that actual endpoint with the original destination intact.
        let prefix_stopped = || interruption().is_err();
        if let Some(measurement) = blocked.failure.measurement
            && measurement.checked_arc_yards >= LOCAL_CONNECTOR_CELL
            && let Some((end, mut prefix)) = self.positive_base_connector_seed(
                request,
                &blocked.base,
                measurement.checked_steps,
                &prefix_stopped,
                &allow_step,
            )
            && request.current.point.distance(end.point) >= LOCAL_CONNECTOR_CELL
        {
            prefix.replan_at_end = true;
            if prefix.integrity_issue().is_none() && !prefix_stopped() && admit(&prefix) {
                interruption()?;
                let tie = tie_index;
                tie_index += 1;
                if record_candidate(
                    CheckedLocalBypass {
                        plan: prefix,
                        via: None,
                    },
                    tie,
                ) {
                    return Ok(best_candidate.into_inner().map(|(_, c)| c));
                }
            }
        }
        interruption()?;
        let probes_stopped = || interruption().is_err();
        let try_waypoints = |waypoints: &[Vec3], via: Vec3| -> Option<CheckedLocalBypass> {
            if probes_stopped() {
                return None;
            }
            let plan = self
                .plan_ground_route_through(
                    request.current,
                    waypoints,
                    request.destination,
                    &probes_stopped,
                )
                .inspect_err(|error| tracing::trace!(connector_failure = "via_route", ?via, ?error))
                .ok()?;
            if plan.integrity_issue().is_some() || !allow_route(&plan) || probes_stopped() {
                tracing::trace!(connector_failure = "via_integrity_risk_or_budget", ?via);
                return None;
            }
            self.preview_ground_route_prefix(
                &plan,
                request.current,
                request.maximum_step,
                request.acceptable_range,
                request.use_3d_arrival,
                &probes_stopped,
            )
            .inspect_err(|error| tracing::trace!(connector_failure = "via_preview", ?via, ?error))
            .ok()?;
            if self.checked_bypass_prefix(&plan, request, &probes_stopped, &allow_step)
                && !probes_stopped()
                && admit(&plan)
            {
                Some(CheckedLocalBypass {
                    plan,
                    via: Some(via),
                })
            } else {
                tracing::trace!(connector_failure = "via_proof_or_admission", ?via);
                None
            }
        };
        let try_via = |via: Vec3| try_waypoints(&[via], via);
        let blocker = segment.1;
        let (bsin, bcos) = (blocker.y - request.current.point.y)
            .atan2(blocker.x - request.current.point.x)
            .sin_cos();
        for offset in [3.0_f32, 5., 8.].into_iter().flat_map(|side| [side, -side]) {
            if probes_stopped() {
                break;
            }
            if let Some(candidate) = try_via(Vec3::new(
                blocker.x - bsin * offset,
                blocker.y + bcos * offset,
                blocker.z,
            )) {
                interruption()?;
                let tie = tie_index;
                tie_index += 1;
                if record_candidate(candidate, tie) {
                    return Ok(best_candidate.into_inner().map(|(_, c)| c));
                }
            }
        }
        let start = request.current.point;
        let (sin, cos) = (request.destination.y - start.y)
            .atan2(request.destination.x - start.x)
            .sin_cos();
        // Prefer forward/lateral bypasses before backing away from the wall.
        for (ahead, offset) in BYPASS_OFFSETS
            .into_iter()
            .flat_map(|(ahead, side)| [(ahead, side), (ahead, -side)])
        {
            if probes_stopped() {
                break;
            }
            let via = Vec3::new(
                start.x + cos * ahead - sin * offset,
                start.y + sin * ahead + cos * offset,
                start.z,
            );
            if let Some(candidate) = try_via(via) {
                interruption()?;
                let tie = tie_index;
                tie_index += 1;
                if record_candidate(candidate, tie) {
                    return Ok(best_candidate.into_inner().map(|(_, c)| c));
                }
            }
        }
        // When standing flush against a wide flat wall or railing, single-via
        // diagonals clip the corner. Step back slightly, clear the end
        // laterally, then cross forward before rejoining the destination.
        let dist = (request.destination.x - start.x).hypot(request.destination.y - start.y);
        let cross = (dist * 0.6).clamp(4.0, 8.0);
        const BACK_OFF: f32 = 1.5;
        for side in [8.0_f32, 10., 12.].into_iter().flat_map(|s| [s, -s]) {
            if probes_stopped() {
                break;
            }
            let via1 = Vec3::new(
                start.x - cos * BACK_OFF - sin * side,
                start.y - sin * BACK_OFF + cos * side,
                start.z,
            );
            let via2 = Vec3::new(via1.x + cos * cross, via1.y + sin * cross, start.z);
            if let Some(candidate) = try_waypoints(&[via1, via2], via1) {
                interruption()?;
                let tie = tie_index;
                tie_index += 1;
                if record_candidate(candidate, tie) {
                    return Ok(best_candidate.into_inner().map(|(_, c)| c));
                }
            }
        }
        if best_candidate
            .borrow()
            .as_ref()
            .is_some_and(|(_, best)| !best.plan.requires_replan_at_end())
        {
            return Ok(best_candidate.into_inner().map(|(_, c)| c));
        }
        let connector_cutoff = || false;
        let hard_stopped = || interruption().is_err();
        let plan = self.plan_local_connector_from_blocked(
            blocked,
            (Instant::now(), profile),
            &hard_stopped,
            &connector_cutoff,
            &allow_step,
            &admit,
        );
        interruption()?;
        if let Some(plan) = plan.filter(|plan| plan.integrity_issue().is_none() && admit(plan)) {
            let tie = tie_index;
            record_candidate(CheckedLocalBypass { plan, via: None }, tie);
        }
        interruption()?;
        Ok(best_candidate.into_inner().map(|(_, c)| c))
    }

    /// Cache up to three more checked segments. Near the goal require
    /// arrival. Farther out require progress and a substantial second leg.
    /// Each seam still needs a fresh check before use.
    pub fn prepare_ground_continuation(
        &self,
        next: &mut CheckedGroundHorizon,
        request: GroundStaticJoinRequest,
        cancelled: &(dyn Fn() -> bool + Sync),
        allowed: impl Fn(WorldPosition, Vec3) -> bool,
    ) -> bool {
        let origin = request.current.point;
        let distance = origin.distance(request.destination);
        let mut chain = Vec::new();
        let mut current = &*next;
        for index in 0..4 {
            let end = current.endpoint.point;
            let remaining = end.distance(request.destination);
            let close = distance <= 25.;
            let progress = distance - remaining;
            if !current.segment.requires_replan_at_end()
                || (!close
                    && index >= 1
                    && progress >= 12.
                    && current.segment.points().len() >= 13
                    && (distance > 45.
                        || (end.z - request.destination.z).abs() + 0.3
                            < (origin.z - request.destination.z).abs()
                        || (end.z - request.destination.z).abs() < 1.))
            {
                let mut cursor = next;
                for after in chain {
                    cursor = cursor.prepared.insert(Box::new(after));
                }
                return true;
            }
            if index == 3 {
                break;
            }
            let Some(hint) = &current.continuation_hint else {
                break;
            };
            let Some(after) = self.checked_ground_horizon(
                hint,
                GroundStaticJoinRequest {
                    current: current.endpoint,
                    ..request
                },
                cancelled,
                &allowed,
            ) else {
                break;
            };
            chain.push(after);
            current = chain.last().unwrap();
        }
        false
    }

    pub fn local_ground_alternate(
        &self,
        request: GroundStaticJoinRequest,
        cancelled: &(dyn Fn() -> bool + Sync),
        mut admit: impl FnMut(&PlannedRoute) -> bool,
    ) -> Option<PlannedRoute> {
        let start = request.current.point;
        let (sin, cos) = (request.destination.y - start.y)
            .atan2(request.destination.x - start.x)
            .sin_cos();
        let at = |a: f32, b: f32, z| {
            Vec3::new(start.x + cos * a - sin * b, start.y + sin * a + cos * b, z)
        };
        // A long lateral dogleg can miss a narrow approach to the arrival
        // area. Try short arcs around the goal, keeping the original endpoint
        // and the same checked continuation requirement.
        let radius = 2. * request.acceptable_range;
        let distance = start.distance(request.destination);
        if distance < 12. && radius >= request.maximum_step && radius < distance {
            let bearing = (start.y - request.destination.y).atan2(start.x - request.destination.x);
            for offset in [-1., 1., -0.75, 0.75, -1.25, 1.25] {
                if cancelled() {
                    return None;
                }
                let (dy, dx) = (bearing + offset * std::f32::consts::FRAC_PI_8).sin_cos();
                let via = Vec3::new(
                    request.destination.x + radius * dx,
                    request.destination.y + radius * dy,
                    request.destination.z,
                );
                if let Ok(plan) =
                    self.plan_ground_route_via(request.current, via, request.destination, cancelled)
                    && !cancelled()
                    && plan.integrity_issue().is_none()
                    && admit(&plan)
                {
                    return Some(plan);
                }
            }
        }
        // Near the goal, try to get around the obstruction laterally
        // before adding distance along the blocked direction. Farther out,
        // try modest forward and lateral probes before negative retreat steps.
        let (sides, advances): (&[f32], &[f32]) = if start.distance(request.destination) < 12. {
            (
                &[8., 9., 10., 7., 6., 5., 4., 3., 2.],
                &[0., 2., -2., -4., -3.],
            )
        } else {
            (&[4., 6., 8., 10., 5.], &[2., 0., 4., -2., -4., -6., 8.])
        };
        for &side in sides {
            for &ahead in advances {
                for offset in [side, -side] {
                    if cancelled() {
                        return None;
                    }
                    let via = [
                        at(ahead, offset, start.z),
                        at(ahead + 8., offset, request.destination.z),
                    ];
                    if let Ok(plan) = self.plan_ground_route_through(
                        request.current,
                        &via,
                        request.destination,
                        cancelled,
                    ) && !cancelled()
                        && plan.integrity_issue().is_none()
                        && admit(&plan)
                    {
                        return Some(plan);
                    }
                }
            }
        }
        None
    }

    /// Find a short, fully checked approach when the ordinary routes are
    /// blocked or would retrace the same ground. Retain the original goal.
    pub fn plan_progress_connector(
        &self,
        request: GroundStaticJoinRequest,
        stopped: &(dyn Fn() -> bool + Sync),
        allow_step: impl Fn(WorldPosition, Vec3) -> bool,
        allow_route: impl Fn(&PlannedRoute) -> bool,
    ) -> Option<PlannedRoute> {
        self.plan_progress_connector_with_history(request, stopped, allow_step, allow_route, |_| {
            false
        })
    }

    pub fn plan_progress_connector_with_history(
        &self,
        request: GroundStaticJoinRequest,
        stopped: &(dyn Fn() -> bool + Sync),
        allow_step: impl Fn(WorldPosition, Vec3) -> bool,
        allow_route: impl Fn(&PlannedRoute) -> bool,
        reverses: impl Fn(&PlannedRoute) -> bool,
    ) -> Option<PlannedRoute> {
        if stopped() || !request.maximum_step.is_finite() || request.maximum_step <= 0. {
            return None;
        }
        let origin = request.current;
        let distance = origin.point.distance(request.destination);
        let heading =
            (request.destination.y - origin.point.y).atan2(request.destination.x - origin.point.x);
        let mut best: Option<(crate::route::GroundCandidateScore, PlannedRoute)> = None;
        let mut tie_index = 0_usize;
        for reach in [8., 5., 3., 2.] {
            if reach >= distance {
                continue;
            }
            // If every admitted departure turns back, probe the flanks
            // before shortening the stride. Keep the checked retreat as fallback.
            for angle in [
                0_f32, -15., 15., -30., 30., -45., 45., -60., 60., -75., 75., -90., 90., -105.,
                105.,
            ] {
                let flank = angle.abs() > 60.;
                if flank
                    && !best
                        .as_ref()
                        .is_some_and(|(score, _)| score.reverses_travel)
                {
                    break;
                }
                if stopped() {
                    return best.map(|(_, plan)| plan);
                }
                let (sin, cos) = (heading + angle.to_radians()).sin_cos();
                let point = Vec3::new(
                    origin.point.x + cos * reach,
                    origin.point.y + sin * reach,
                    origin.point.z,
                );
                let Ok(target) = self
                    .project_grounded_waypoint_until(WorldPosition { point, ..origin }, stopped)
                else {
                    continue;
                };
                if let Some((end, mut plan)) = self.prove_local_connector_leg(
                    request,
                    origin,
                    target.point,
                    reach * 1.35,
                    stopped,
                    &allow_step,
                ) && (flank || end.point.distance(request.destination) + 1.5 < distance)
                {
                    plan.destination = request.destination;
                    plan.corridor = None;
                    plan.independent_legs = None;
                    plan.pending_suffix = None;
                    plan.replan_at_end = true;
                    plan.connector_prefix_len = plan.points.len();
                    if plan.integrity_issue().is_none()
                        && RouteCursor::tracks_connector(&plan)
                        && allow_route(&plan)
                        && !stopped()
                    {
                        let score = crate::route::GroundCandidateScore::from_points(
                            plan.points(),
                            origin.point,
                            request.destination,
                            true,
                            false,
                            reverses(&plan),
                            tie_index,
                        );
                        tie_index += 1;
                        if best
                            .as_ref()
                            .is_none_or(|(best_score, _)| score.is_better_than(best_score))
                        {
                            best = Some((score, plan));
                        }
                        if angle == 0. && !score.reverses_travel {
                            return best.map(|(_, plan)| plan);
                        }
                    }
                }
            }
            if best
                .as_ref()
                .is_some_and(|(score, _)| !score.reverses_travel)
            {
                return best.map(|(_, plan)| plan);
            }
        }
        best.map(|(_, plan)| plan)
    }

    /// A bounded departure from the exact origin of a confirmed zero-step
    /// static rejection. A departure is only useful with a separately
    /// admitted positive continuation; no unchecked tail is returned.
    pub fn plan_blocked_departure(
        &self,
        blocked: &BlockedGroundCandidate,
        stopped: &(dyn Fn() -> bool + Sync),
        reserve: impl FnOnce(&GroundDepartureWitness) -> bool,
        completed: impl FnOnce(GroundDepartureWitness),
        allow_step: impl Fn(WorldPosition, Vec3) -> bool,
        admit_onward: impl Fn(
            &CheckedGroundHorizon,
            &(dyn Fn() -> bool + Sync),
        ) -> Option<CheckedGroundHorizon>,
    ) -> Option<CheckedGroundHorizon> {
        self.plan_blocked_departure_with_retreat(
            blocked,
            stopped,
            reserve,
            completed,
            allow_step,
            admit_onward,
            None,
        )
    }

    /// A necessary retreat is a separate, opt-in alternative after the
    /// existing nonreversing departure search completed without a candidate.
    /// The incoming bearing must be supplied by current operational history.
    #[allow(clippy::too_many_arguments)]
    pub fn plan_blocked_departure_with_retreat(
        &self,
        blocked: &BlockedGroundCandidate,
        stopped: &(dyn Fn() -> bool + Sync),
        reserve: impl FnOnce(&GroundDepartureWitness) -> bool,
        completed: impl FnOnce(GroundDepartureWitness),
        allow_step: impl Fn(WorldPosition, Vec3) -> bool,
        admit_onward: impl Fn(
            &CheckedGroundHorizon,
            &(dyn Fn() -> bool + Sync),
        ) -> Option<CheckedGroundHorizon>,
        retreat: Option<(f32, &GroundDepartureAdmission<'_>)>,
    ) -> Option<CheckedGroundHorizon> {
        let request = blocked.request;
        let segment = blocked.failure.segment?;
        if stopped()
            || !Weak::ptr_eq(&blocked.scope, &Arc::downgrade(&self.route))
            || !blocked.failure.static_obstruction
            || blocked.failure.error != NavigationError::LocalGeometryBlocked
            || blocked
                .failure
                .measurement
                .is_none_or(|m| m.checked_steps != 0)
            || segment.0 != request.current
            || blocked.base.integrity_issue().is_some()
            || !request.maximum_step.is_finite()
            || request.maximum_step <= 0.
        {
            return None;
        }
        // Capture the exact fresh static rejection and the same current
        // MMAP/VMAP assets in the existing bounded asset-evidence collector.
        let navigation = self.navigation.as_ref()?;
        let witness_probe = self.isolated_probe(request.maximum_step.min(0.7));
        let mut assets = VisionAssetEvidence {
            origin_surface: None,
            assets: Default::default(),
        };
        let step = MovementStep {
            next: segment.1,
            ground_heights: None,
            remaining: segment.0.point.distance(segment.1),
            remaining_basis: RouteDistanceBasis::ThreeD,
            remaining_target: segment.1,
        };
        if witness_probe
            .validate_local_geometry_capture(navigation, segment.0, step, Some(&mut assets))
            .is_ok()
            || witness_probe.local_geometry_failure(segment.0)
                != Some(LocalGeometryFailureKind::StaticObstruction)
            || !assets.current()
            || stopped()
        {
            return None;
        }
        let mut witness = GroundDepartureWitness {
            context: request.context,
            origin: request.current,
            blocked_next: segment.1,
            destination: request.destination,
            acceptable_range: request.acceptable_range,
            use_3d_arrival: request.use_3d_arrival,
            maximum_step: request.maximum_step,
            completion: None,
            assets,
        };
        if !reserve(&witness) {
            return None;
        }
        let work = PlanningWork::default();
        let expired = || stopped() || !work.take_checkpoint();
        let origin = request.current;
        let blocker_heading = (segment.1.y - origin.point.y).atan2(segment.1.x - origin.point.x);
        let maximum_step = request.maximum_step.min(0.7);
        let probe = self.isolated_probe(maximum_step);
        let full_hint_cost = blocked
            .base
            .measurements(origin)?
            .planned_polyline
            .three_d_yards;
        // Preserve the existing ordinary candidate order, budget, and admission.
        for offset in [180_f32, 150., 210., 120., 240., 90., 270.] {
            if expired() {
                return None;
            }
            let angle = blocker_heading + offset.to_radians();
            let Some(mut first) = self.checked_blocked_departure_prefix(
                blocked,
                &probe,
                angle,
                3,
                full_hint_cost,
                &expired,
                &allow_step,
            ) else {
                continue;
            };
            if let Some(mut next) = admit_onward(&first, &expired)
                && next.segment.targets(request.destination)
                && next.segment.points().first() == Some(&first.endpoint.point)
                && !expired()
            {
                next.prepared = None;
                next.continuation_hint = None;
                first.prepared = Some(Box::new(next));
                witness.completion = Some(GroundDepartureCompletion::Selected);
                completed(witness);
                return Some(first);
            }
        }
        if expired() {
            return None;
        }
        if let Some((incoming, admit_retreat)) =
            retreat.filter(|(incoming, _)| incoming.is_finite())
        {
            // Evaluate both shoulders of the actual incoming bearing. A
            // 35-degree departure from directly backward avoids retracing
            // the incoming line. Rank only independently proved lateral
            // displacement, not a map coordinate or semantic target chord.
            let mut candidates = Vec::with_capacity(2);
            for offset in [145_f32, -145.] {
                if stopped() {
                    return None;
                }
                let Some(first) = self.checked_blocked_departure_prefix(
                    blocked,
                    &probe,
                    incoming + offset.to_radians(),
                    1,
                    full_hint_cost,
                    stopped,
                    &allow_step,
                ) else {
                    continue;
                };
                if let Some(score) = necessary_retreat_lateral_score(
                    origin.point,
                    incoming,
                    segment.1,
                    first.endpoint.point,
                ) {
                    candidates.push((score, first));
                }
            }
            candidates.sort_by(|a, b| b.0.total_cmp(&a.0));
            let attempted = !candidates.is_empty();
            for (_, mut first) in candidates {
                if stopped() {
                    return None;
                }
                if let Some(mut next) = admit_retreat(&first, stopped)
                    && next.segment.targets(request.destination)
                    && next.segment.points().first() == Some(&first.endpoint.point)
                    && let Some(third) = next.prepared.as_mut()
                    && third.segment.targets(request.destination)
                    && third.segment.points().first() == Some(&next.endpoint.point)
                    && !stopped()
                {
                    // Only the two explicit checked successors survive. A
                    // future seam is still subject to ordinary actual rebase.
                    third.continuation_hint = None;
                    third.prepared = None;
                    next.continuation_hint = None;
                    first.prepared = Some(Box::new(next));
                    witness.completion = Some(GroundDepartureCompletion::Selected);
                    completed(witness);
                    return Some(first);
                }
            }
            // The local connector may have consumed an optional search
            // bound. Do not turn incomplete onward evidence into an exact
            // persistent negative attempt across unrelated objectives.
            if attempted {
                return None;
            }
        }
        if !stopped() {
            witness.completion = Some(GroundDepartureCompletion::Exhausted);
            completed(witness);
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn checked_blocked_departure_prefix(
        &self,
        blocked: &BlockedGroundCandidate,
        probe: &MovementController,
        angle: f32,
        max_legs: usize,
        full_hint_cost: f32,
        stopped: &(dyn Fn() -> bool + Sync),
        allow_step: &impl Fn(WorldPosition, Vec3) -> bool,
    ) -> Option<CheckedGroundHorizon> {
        let request = blocked.request;
        let origin = request.current;
        let maximum_step = request.maximum_step.min(0.7);
        let mut current = origin;
        let mut legs = Vec::new();
        let mut support = ExactGroundSupportChain::new();
        for _ in 0..max_legs {
            if stopped() {
                return None;
            }
            let Some((_, _, step)) =
                self.short_ground_candidate(probe, current, angle, 0.8, false, stopped)
            else {
                break;
            };
            if !probe.strictly_clear_ground_step(current, step.next)
                || current.point.distance(step.next) > maximum_step
                || !allow_step(current, step.next)
                || (step.next.x - current.point.x) * angle.cos()
                    + (step.next.y - current.point.y) * angle.sin()
                    <= 0.
                || step.next.distance(origin.point) <= current.point.distance(origin.point)
            {
                break;
            }
            let exact = {
                let guard = lock_recover(&probe.geometry);
                guard.as_ref().and_then(|e| {
                    let probes = e.probes.clone()?;
                    let surfaces = e
                        .sample
                        .as_ref()?
                        .exact_surfaces
                        .iter()
                        .copied()
                        .collect::<Option<Vec<_>>>()?;
                    (probes.len() == surfaces.len())
                        .then_some(ExactGroundStepSupport { probes, surfaces })
                })
            };
            support.push(exact);
            legs.push((current, step.next));
            current = WorldPosition {
                point: step.next,
                // The existing proof replay retains the initial heading;
                // heading selection is independent of physical proof.
                ..current
            };
        }
        if legs.is_empty() || stopped() {
            return None;
        }
        let mut plan = self
            .checked_connector_segments(
                origin,
                request.destination,
                legs.clone(),
                &blocked.base,
                stopped,
            )
            .or_else(|| {
                self.checked_connector_support_fallback(
                    request, &legs, &support, stopped, allow_step,
                )
            })?;
        plan.connector_prefix_len = plan.points.len();
        plan.replan_at_end = true;
        let mut first = self.checked_ground_horizon(&plan, request, stopped, allow_step)?;
        if first.endpoint.point != current.point
            || first.segment.points().len() != legs.len() + 1
            || first
                .segment
                .points()
                .iter()
                .skip(1)
                .zip(&legs)
                .any(|(p, (_, next))| p != next)
            || stopped()
        {
            return None;
        }
        first.continuation_hint = None;
        first.full_hint_cost = full_hint_cost;
        Some(first)
    }

    /// Search short connected legs around a confirmed static obstruction.
    /// Each admitted leg has a positive execution proof; a partial result
    /// contains no unproved remainder and requires planning again at its end.
    pub fn plan_local_connector(
        &self,
        request: GroundStaticJoinRequest,
        cancelled: &(dyn Fn() -> bool + Sync),
        optional_cutoff: &(dyn Fn() -> bool + Sync),
        allowed: impl Fn(WorldPosition, Vec3) -> bool,
    ) -> Option<PlannedRoute> {
        self.plan_local_connector_admitted(request, cancelled, optional_cutoff, allowed, |_| true)
    }

    /// Local-only version for a proved short contact where remote via probes
    /// would repeat the same blocked edge. Uses the existing connector budget.
    pub fn plan_local_connector_admitted(
        &self,
        request: GroundStaticJoinRequest,
        cancelled: &(dyn Fn() -> bool + Sync),
        optional_cutoff: &(dyn Fn() -> bool + Sync),
        allowed: impl Fn(WorldPosition, Vec3) -> bool,
        admit: impl Fn(&PlannedRoute) -> bool,
    ) -> Option<PlannedRoute> {
        self.plan_connector_for_departure(
            request,
            cancelled,
            optional_cutoff,
            allowed,
            admit,
            false,
        )
    }

    /// Only the typed one-step retreat asks for a fresh join around a floor
    /// discontinuity. This never turns a floor failure into static evidence.
    pub fn plan_retreat_successor_admitted(
        &self,
        request: GroundStaticJoinRequest,
        cancelled: &(dyn Fn() -> bool + Sync),
        allowed: impl Fn(WorldPosition, Vec3) -> bool,
        admit: impl Fn(&PlannedRoute) -> bool,
    ) -> Option<PlannedRoute> {
        self.plan_connector_for_departure(request, cancelled, &|| false, allowed, admit, true)
    }

    fn plan_connector_for_departure(
        &self,
        request: GroundStaticJoinRequest,
        cancelled: &(dyn Fn() -> bool + Sync),
        optional_cutoff: &(dyn Fn() -> bool + Sync),
        allowed: impl Fn(WorldPosition, Vec3) -> bool,
        admit: impl Fn(&PlannedRoute) -> bool,
        retreat: bool,
    ) -> Option<PlannedRoute> {
        let started = Instant::now();
        let work = PlanningWork::default();
        let primary_stopped = || cancelled() || optional_cutoff() || !work.take_checkpoint();
        if primary_stopped() || !request.maximum_step.is_finite() || request.maximum_step <= 0. {
            return None;
        }
        let base = self
            .plan_route_cancellable(request.current, request.destination, &primary_stopped)
            .ok()?;
        if base.integrity_issue().is_some() {
            return None;
        }
        let (preview, blocked) =
            self.preview_ground_bypass_candidate(&base, request, false, &primary_stopped);
        if retreat
            && let Err(failure) = preview
            && failure.error == NavigationError::FloorDiscontinuity
            && !failure.static_obstruction
            && !primary_stopped()
        {
            // The original mesh projection only anchors the rejoin search.
            // No prefix across the failed floor is inherited or authorized.
            let anchor = *base.points.first()?;
            return self.search_join_from_hint(
                request,
                &base,
                (request.current, anchor),
                None,
                (started, LocalConnectorSearchProfile::Legacy),
                cancelled,
                optional_cutoff,
                &allowed,
                &admit,
            );
        }
        self.plan_local_connector_from_blocked(
            &blocked?,
            (started, LocalConnectorSearchProfile::Legacy),
            cancelled,
            optional_cutoff,
            &allowed,
            &admit,
        )
    }

    fn plan_local_connector_from_blocked(
        &self,
        candidate: &BlockedGroundCandidate,
        (started, profile): (Instant, LocalConnectorSearchProfile),
        cancelled: &(dyn Fn() -> bool + Sync),
        optional_cutoff: &(dyn Fn() -> bool + Sync),
        allowed: &impl Fn(WorldPosition, Vec3) -> bool,
        admit: &impl Fn(&PlannedRoute) -> bool,
    ) -> Option<PlannedRoute> {
        let failure = &candidate.failure;
        self.search_join_from_hint(
            candidate.request,
            &candidate.base,
            failure.segment.filter(|_| failure.static_obstruction)?,
            failure.measurement,
            (started, profile),
            cancelled,
            optional_cutoff,
            allowed,
            admit,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn search_join_from_hint(
        &self,
        request: GroundStaticJoinRequest,
        base: &PlannedRoute,
        blocked: (WorldPosition, Vec3),
        measurement: Option<GroundPreviewMeasurement>,
        (started, profile): (Instant, LocalConnectorSearchProfile),
        cancelled: &(dyn Fn() -> bool + Sync),
        optional_cutoff: &(dyn Fn() -> bool + Sync),
        allowed: &impl Fn(WorldPosition, Vec3) -> bool,
        admit: &impl Fn(&PlannedRoute) -> bool,
    ) -> Option<PlannedRoute> {
        let work = PlanningWork::default();
        let expired = || optional_cutoff() || !work.take_checkpoint();
        let stopped = || cancelled() || expired();
        let primary_expired = expired;
        let primary_stopped = stopped;
        let mut stats = LocalConnectorStats::default();
        // A failed join depends on the exact support, incoming prefix and
        // remaining budget. It cannot veto a different pose in the same cell.
        let result = (|| {
            let start = request.current;
            if primary_stopped() || !request.maximum_step.is_finite() || request.maximum_step <= 0.
            {
                return None;
            }

            let all_targets = local_connector_targets(start.point, &base.points, blocked.1)?;
            let mut targets = all_targets.clone();
            if targets
                .iter()
                .any(|target| (target.z - blocked.1.z).abs() <= crate::vmap::FLOOR_MATCH_YARDS)
            {
                targets.retain(|target| {
                    (target.z - blocked.1.z).abs() <= crate::vmap::FLOOR_MATCH_YARDS
                });
            }
            let blocked_arc = local_connector_route_arc(
                start.point,
                &base.points,
                blocked.1,
                GROUND_PREVIEW_HORIZON_YARDS + 4.,
            )
            .0;
            // The base preview already found a local, confirmed witness. Use
            // positively checked steps up to it as a search seed instead of
            // expanding a grid across a previously checked broad room.
            let seed_steps = measurement.map_or(0, |measurement| {
                if measurement.checked_arc_yards >= 6. {
                    measurement.checked_steps
                } else {
                    0
                }
            });
            let seed = self.positive_base_connector_seed(
                request,
                base,
                seed_steps,
                &primary_stopped,
                allowed,
            );
            let seed = match seed {
                Some((pose, prefix))
                    if blocked.0.point.distance(pose.point) <= LOCAL_CONNECTOR_END_RANGE =>
                {
                    self.positive_short_connector_seed(
                        GroundStaticJoinRequest {
                            current: pose,
                            ..request
                        },
                        &primary_stopped,
                        allowed,
                    )
                    .and_then(|(end, leg)| {
                        append_local_connector_leg(&prefix, leg).map(|plan| (end, plan))
                    })
                    .or(Some((pose, prefix)))
                }
                // The exact stair origin can be outside the navmesh surface
                // sampling band even when a positively checked projected
                // recovery exists. Start with that existing candidate there.
                None if blocked.0.point.distance(start.point) <= LOCAL_CONNECTOR_END_RANGE
                    && self.ground_surface_identity(start).is_none() =>
                {
                    self.positive_short_connector_seed(request, &primary_stopped, &allowed)
                }
                other => other,
            };
            let geometry = LocalConnectorGeometry {
                graph: base.corridor.clone(),
                start,
                destination: request.destination,
                targets,
                blocked,
                base_points: base.points.clone(),
                blocked_arc,
            };
            let primary = search_local_connector(
                &geometry,
                seed,
                LocalConnectorSearchControl {
                    profile,
                    cancelled,
                    expired: &primary_expired,
                    admit,
                },
                |pose, point| {
                    self.prove_local_connector_leg(
                        request,
                        pose,
                        point,
                        4.,
                        &primary_stopped,
                        allowed,
                    )
                },
                |pose, prefix| {
                    self.prove_local_connector_rejoin(
                        request,
                        pose,
                        prefix,
                        &geometry,
                        &primary_stopped,
                        allowed,
                    )
                },
                &mut stats,
            );
            if primary.as_ref().is_some_and(|plan| !plan.replan_at_end) || stopped() {
                return primary;
            }
            // A failed primary search or checked partial is not a reason to
            // consume the route job indefinitely. Use the reserved tail of the
            // local budget for an alternate positively checked continuation.
            let fallback_geometry = LocalConnectorGeometry {
                targets: all_targets,
                ..geometry
            };
            let mut best = primary;
            let choose = |candidate: PlannedRoute, best: &mut Option<PlannedRoute>| {
                if candidate.replan_at_end
                    && best.as_ref().is_some_and(|prior| {
                        !(candidate.points.len() > prior.points.len()
                            && candidate.points.starts_with(&prior.points))
                    })
                {
                    return None;
                }
                if !admit(&candidate) || cancelled() {
                    return None;
                }
                preserve_connector_fallback(candidate, best)
            };
            // Try the exact already-proved incumbent end, not the original
            // start or a second validation of its accepted connector legs.
            if let Some(mut prefix) = best.clone() {
                prefix.replan_at_end = false;
                prefix.exact_connector_terminal = false;
                let end = WorldPosition {
                    point: *prefix.points.last()?,
                    ..start
                };
                if let Some(joined) = self.prove_local_connector_rejoin(
                    request,
                    end,
                    &prefix,
                    &fallback_geometry,
                    &stopped,
                    allowed,
                ) && let Some(full) = choose(joined, &mut best)
                {
                    return Some(full);
                }
            }
            if stopped() {
                return best;
            }
            // Use the exact current witness for a bounded Clear sidestep. If
            // it is a few positive steps ahead, prove that local base prefix
            // once rather than restarting a new grid from the original pose.
            let witness_seed = if blocked.0.point.distance(start.point) <= LOCAL_CONNECTOR_END_RANGE
            {
                Some((
                    start,
                    planned_route(
                        start.map,
                        request.destination,
                        vec![start.point],
                        vec![None],
                    )
                    .ok()?,
                ))
            } else if let Some(mut prefix) = best.clone()
                && prefix.points.last().is_some_and(|point| {
                    point.distance(blocked.0.point) <= LOCAL_CONNECTOR_END_RANGE
                })
            {
                prefix.replan_at_end = false;
                prefix.exact_connector_terminal = false;
                Some((
                    WorldPosition {
                        point: *prefix.points.last()?,
                        ..start
                    },
                    prefix,
                ))
            } else if seed_steps == 0 {
                self.positive_base_connector_seed(
                    request,
                    base,
                    measurement.map_or(0, |m| m.checked_steps),
                    &stopped,
                    allowed,
                )
                .filter(|(pose, _)| {
                    pose.point.distance(blocked.0.point) <= LOCAL_CONNECTOR_END_RANGE
                })
            } else {
                None
            };
            if let Some((witness, prefix)) = witness_seed {
                let short_request = GroundStaticJoinRequest {
                    current: witness,
                    ..request
                };
                let mut first_seed = None;
                let mut first_side = None;
                let side = |point: Vec3| {
                    let dx = blocked.1.x - blocked.0.point.x;
                    let dy = blocked.1.y - blocked.0.point.y;
                    dx * (point.y - witness.point.y) - dy * (point.x - witness.point.x)
                };
                // Check two distinct sides only within the reserved tail. A
                // successful small step is not arrival or a whole-route proof.
                for _ in 0..2 {
                    if stopped() {
                        break;
                    }
                    let candidate =
                        self.positive_short_connector_seed(short_request, &stopped, &|from, to| {
                            allowed(from, to)
                                && first_side.is_none_or(|prior: f32| side(to) * prior < -0.001)
                        });
                    let Some((pose, leg)) = candidate else {
                        break;
                    };
                    let Some(seed) = append_local_connector_leg(&prefix, leg) else {
                        break;
                    };
                    if first_side.is_none() {
                        first_side = Some(side(pose.point));
                        first_seed = Some((pose, seed.clone()));
                    }
                    if let Some(joined) = self.prove_local_connector_rejoin(
                        request,
                        pose,
                        &seed,
                        &fallback_geometry,
                        &stopped,
                        allowed,
                    ) && let Some(full) = choose(joined, &mut best)
                    {
                        return Some(full);
                    }
                }
                // Follow a few additional short Clear steps only inside the
                // reserved tail. A narrow corner may need more than one
                // sidestep before ordinary onward geometry can rejoin.
                if let Some((mut pose, mut chain)) = first_seed.clone() {
                    for _ in 0..3 {
                        if stopped() {
                            break;
                        }
                        let Some((end, leg)) = self.positive_short_connector_seed(
                            GroundStaticJoinRequest {
                                current: pose,
                                ..request
                            },
                            &stopped,
                            &|from, to| {
                                allowed(from, to)
                                    && chain.points[..chain.points.len().saturating_sub(1)]
                                        .iter()
                                        .all(|prior| prior.distance(to) > LOCAL_CONNECTOR_END_RANGE)
                            },
                        ) else {
                            break;
                        };
                        let Some(next_chain) = append_local_connector_leg(&chain, leg) else {
                            break;
                        };
                        pose = end;
                        chain = next_chain;
                        if let Some(joined) = self.prove_local_connector_rejoin(
                            request,
                            pose,
                            &chain,
                            &fallback_geometry,
                            &stopped,
                            allowed,
                        ) && let Some(full) = choose(joined, &mut best)
                        {
                            return Some(full);
                        }
                    }
                }
                if !stopped()
                    && let Some(seed) = first_seed
                {
                    let alternate = search_local_connector(
                        &fallback_geometry,
                        Some(seed),
                        LocalConnectorSearchControl {
                            profile,
                            cancelled,
                            expired: &expired,
                            admit,
                        },
                        |from, point| {
                            self.prove_local_connector_leg(
                                request, from, point, 4., &stopped, allowed,
                            )
                        },
                        |from, prefix| {
                            self.prove_local_connector_rejoin(
                                request,
                                from,
                                prefix,
                                &fallback_geometry,
                                &stopped,
                                allowed,
                            )
                        },
                        &mut stats,
                    );
                    if let Some(joined) = alternate
                        && let Some(full) = choose(joined, &mut best)
                    {
                        return Some(full);
                    }
                }
            }

            best
        })();
        // An optional search cutoff preserves prior proof. Explicit operator
        // cancellation always discards the result, even after positive work.
        let result = if cancelled() { None } else { result };
        tracing::debug!(
            elapsed_ms = started.elapsed().as_millis(),
            expanded = stats.expanded,
            proven = stats.proven,
            outcome = if cancelled() {
                "cancelled"
            } else if result
                .as_ref()
                .is_some_and(PlannedRoute::requires_replan_at_end)
            {
                "checked_prefix"
            } else if result.is_some() {
                "rejoined"
            } else if expired() {
                "budget_exhausted"
            } else {
                "search_exhausted"
            },
            "local connector search summary"
        );
        result
    }

    fn positive_base_connector_seed(
        &self,
        request: GroundStaticJoinRequest,
        base: &PlannedRoute,
        steps: usize,
        stopped: &(dyn Fn() -> bool + Sync),
        allowed: &impl Fn(WorldPosition, Vec3) -> bool,
    ) -> Option<(WorldPosition, PlannedRoute)> {
        if steps == 0 || stopped() {
            return None;
        }
        let (segments, end, _, _) = self.prove_static_join_prefix(
            base,
            request,
            StaticJoinProofLimits {
                allow_connector_end: false,
                require_clear: false,
                required: 0,
                preferred: steps,
                cancelled: stopped,
                optional_cutoff: &|_| false,
            },
            &|_, step| step.is_none_or(|(from, to)| allowed(from, to)),
        )?;
        if segments.is_empty() {
            return None;
        }
        let mut plan = self.checked_connector_segments(
            request.current,
            request.destination,
            segments,
            base,
            stopped,
        )?;
        plan.connector_prefix_len = plan.points.len();
        // This seed came from the exact original raw base cursor. Preserve
        // only its original advisory, not a claim that the remainder is
        // Clear or that the actor reached the future endpoint.
        if base.map == request.current.map
            && base.destination == request.destination
            && plan.points.first() == Some(&request.current.point)
            && base.directed_corridor().is_some_and(|legs| {
                legs.first().is_some_and(|leg| {
                    leg.requested_origin == request.current.point && leg.map == request.current.map
                }) && legs
                    .last()
                    .is_some_and(|leg| leg.requested_goal == request.destination)
            })
        {
            plan.corridor = base.corridor.clone();
        }
        Some((end, plan))
    }

    fn positive_short_connector_seed(
        &self,
        request: GroundStaticJoinRequest,
        stopped: &(dyn Fn() -> bool + Sync),
        allowed: &impl Fn(WorldPosition, Vec3) -> bool,
    ) -> Option<(WorldPosition, PlannedRoute)> {
        let origin = request.current;
        let heading =
            (request.destination.y - origin.point.y).atan2(request.destination.x - origin.point.x);
        let (goal, candidate) = self
            .plan_short_obstruction_recovery(origin, heading, stopped, |plan, next| {
                plan.integrity_issue().is_none() && allowed(origin, next)
            })
            .ok()??;
        if stopped() {
            return None;
        }
        let probe = self.isolated_probe(request.maximum_step.min(0.7));
        probe.install_route(candidate.clone(), origin.point);
        let step = probe
            .next_step(origin, goal, 0.05, LocomotionMode::Ground)
            .ok()??;
        if stopped()
            || !probe.positively_checked_ground_step(origin, step.next)
            || !allowed(origin, step.next)
            || origin.point.distance(step.next) < 0.15
        {
            return None;
        }
        let end = WorldPosition {
            point: step.next,
            ..origin
        };
        let mut seed = self.checked_connector_segments(
            origin,
            request.destination,
            vec![(origin, step.next)],
            &candidate,
            stopped,
        )?;
        seed.connector_prefix_len = seed.points.len();
        Some((end, seed))
    }

    fn prove_local_connector_leg(
        &self,
        request: GroundStaticJoinRequest,
        pose: WorldPosition,
        point: Vec3,
        maximum_length: f32,
        stopped: &(dyn Fn() -> bool + Sync),
        allowed: &impl Fn(WorldPosition, Vec3) -> bool,
    ) -> Option<(WorldPosition, PlannedRoute)> {
        // The cancellable ground route already projects its endpoint onto
        // a connected MMAP corridor. Validate that exact projected endpoint
        // instead of performing a second independent projection/search.
        let leg = self
            .plan_route_cancellable(pose, point, stopped)
            .inspect_err(|error| {
                tracing::trace!(connector_failure = "leg_route", ?pose, ?point, ?error)
            })
            .ok()?;
        let next = *leg.points.last()?;
        if (next.z - point.z).abs() > crate::vmap::FLOOR_MATCH_YARDS
            || (next.x - point.x).hypot(next.y - point.y) > 0.25
            || leg.surfaces.last().is_none_or(|surface| {
                surface.is_none_or(|s| s.kind != crate::detour::SurfaceKind::Ground)
            })
            || leg.points.len() < 2
            || leg.integrity_issue().is_some()
            || leg
                .points
                .windows(2)
                .map(|w| w[0].distance(w[1]))
                .sum::<f32>()
                > maximum_length
        {
            tracing::trace!(connector_failure="leg_projection_or_integrity",?pose,?point,?next,
                projected_surface=?leg.surfaces.last(), integrity=?leg.integrity_issue(),
                arc=leg.points.windows(2).map(|w| w[0].distance(w[1])).sum::<f32>(),maximum_length);
            return None;
        }
        let steps = ((maximum_length / request.maximum_step).ceil() as usize + 4).clamp(12, 48);
        let mut exact_support = ExactGroundSupportChain::new();
        let (segments, end, true, _) = self.prove_static_join_prefix_observed(
            &leg,
            GroundStaticJoinRequest {
                current: pose,
                destination: next,
                acceptable_range: 0.05,
                use_3d_arrival: false,
                ..request
            },
            StaticJoinProofLimits {
                allow_connector_end: false,
                require_clear: false,
                required: steps,
                preferred: steps,
                cancelled: stopped,
                optional_cutoff: &|_| false,
            },
            &|_, step| step.is_none_or(|(from, to)| allowed(from, to)),
            &mut None,
            StaticJoinCapture {
                support: Some(&mut exact_support),
                ..Default::default()
            },
        )?
        else {
            tracing::trace!(connector_failure = "leg_not_arrived", ?pose, ?point);
            return None;
        };
        if stopped() || (end.point.z - next.z).abs() > crate::vmap::FLOOR_MATCH_YARDS {
            tracing::trace!(
                connector_failure = "leg_end_floor_or_budget",
                ?pose,
                ?point,
                ?end
            );
            return None;
        }
        let checked = self
            .checked_connector_segments(pose, end.point, segments.clone(), &leg, stopped)
            .or_else(|| {
                self.checked_connector_support_fallback(
                    GroundStaticJoinRequest {
                        current: pose,
                        destination: end.point,
                        ..request
                    },
                    &segments,
                    &exact_support,
                    stopped,
                    allowed,
                )
            })
            .or_else(|| {
                tracing::trace!(connector_failure = "leg_metadata", ?pose, ?point, ?end);
                None
            })?;
        Some((end, checked))
    }

    fn checked_connector_segments(
        &self,
        pose: WorldPosition,
        destination: Vec3,
        segments: Vec<(WorldPosition, Vec3)>,
        source: &PlannedRoute,
        stopped: &(dyn Fn() -> bool + Sync),
    ) -> Option<PlannedRoute> {
        // Record the actual checked step endpoints and their route surfaces.
        // The raw navmesh waypoints are not the executed positive proof.
        let points: Vec<_> = std::iter::once(pose.point)
            .chain(segments.into_iter().map(|(_, to)| to))
            .collect();
        let samples: Vec<_> = points.iter().map(|p| [p.x, p.y, p.z]).collect();
        let mut surfaces = self
            .navigation
            .as_ref()?
            .route_surfaces_cancellable(pose.map, &samples, stopped)
            .ok()?;
        // The operational origin can lie slightly below the rasterized
        // navmesh (e.g. a stair tread). The original positive execution proof
        // used the source plan's projected origin surface. Reuse that exact
        // metadata only at this already-proved seam and within its floor band.
        if surfaces.first().is_some_and(Option::is_none) {
            let projected = *source.points.first()?;
            if (projected.x - pose.point.x).hypot(projected.y - pose.point.y) > 0.25
                || (projected.z - pose.point.z).abs() > crate::vmap::FLOOR_MATCH_YARDS
            {
                tracing::trace!(connector_failure="metadata_origin_projection", ?pose, ?projected,
                    source_surface=?source.surfaces.first(), missing_surfaces=?surfaces.iter().enumerate().filter_map(|(index,s)| s.is_none().then_some(index)).collect::<Vec<_>>());
                return None;
            }
            *surfaces.first_mut()? = *source.surfaces.first()?;
        }
        // Some collision-floor points sit outside the narrow metadata-only
        // sampling band even though the source corridor positively checked
        // them. Re-project onto the already-authorized source polygon at the
        // actual XY, and retain only the existing floor-matched ground identity.
        let navigation = self.navigation.as_ref()?;
        for (index, surface) in surfaces.iter_mut().enumerate() {
            if stopped() {
                return None;
            }
            if surface.is_some() {
                continue;
            }
            let point = points[index];
            let mut seen = std::collections::BTreeSet::new();
            let mut best = None::<(f32, RouteSurface)>;
            for known in &source.surfaces {
                if stopped() {
                    return None;
                }
                let Some(known) = known else {
                    continue;
                };
                if known.kind != crate::detour::SurfaceKind::Ground || !seen.insert(known.identity)
                {
                    continue;
                }
                let Some(height) =
                    navigation.height_on_route_surface(*known, [point.x, point.y, point.z])
                else {
                    continue;
                };
                let gap = (height - point.z).abs();
                if gap <= crate::vmap::FLOOR_MATCH_YARDS
                    && best.as_ref().is_none_or(|(old, _)| gap < *old)
                {
                    best = Some((gap, RouteSurface { height, ..*known }));
                }
            }
            *surface = best.map(|(_, surface)| surface);
        }
        if stopped()
            || surfaces
                .iter()
                .any(|surface| surface.is_none_or(|s| s.kind != crate::detour::SurfaceKind::Ground))
        {
            tracing::trace!(connector_failure="metadata_later_surface_or_budget", ?pose, ?destination,
                missing_surfaces=?surfaces.iter().enumerate().filter_map(|(index,s)| s.is_none().then_some((index,points[index]))).collect::<Vec<_>>());
            return None;
        }
        planned_route(pose.map, destination, points, surfaces)
            .inspect_err(|error| {
                tracing::trace!(
                    connector_failure = "metadata_plan_integrity",
                    ?pose,
                    ?destination,
                    ?error
                )
            })
            .ok()
    }

    /// A metadata projection can miss a positively proved WMO contact
    /// when the raster mesh floor sits above it. Reuse only the actual sampled
    /// Ground identities from the same Clear proof and replay the exact shape.
    fn checked_connector_support_fallback(
        &self,
        request: GroundStaticJoinRequest,
        segments: &[(WorldPosition, Vec3)],
        evidence: &ExactGroundSupportChain,
        stopped: &(dyn Fn() -> bool + Sync),
        allowed: &impl Fn(WorldPosition, Vec3) -> bool,
    ) -> Option<PlannedRoute> {
        if stopped() || segments.is_empty() || evidence.len() != segments.len() {
            return None;
        }
        let navigation = self.navigation.as_ref()?;
        let mut points = vec![request.current.point];
        let mut surfaces = Vec::new();
        for ((from, to), exact) in segments.iter().zip(evidence) {
            let exact = exact.as_ref()?;
            if from.map != request.current.map
                || points.last() != Some(&from.point)
                || exact.probes.first() != Some(&[from.point.x, from.point.y, from.point.z])
                || exact.probes.last() != Some(&[to.x, to.y, to.z])
                || !navigation.exact_ground_support_current(
                    from.map,
                    &exact.probes,
                    &exact.surfaces,
                    stopped,
                )
            {
                return None;
            }
            let first = *exact.surfaces.first()?;
            let last = *exact.surfaces.last()?;
            if surfaces
                .last()
                .is_some_and(|surface| *surface != Some(first))
            {
                return None;
            }
            if surfaces.is_empty() {
                surfaces.push(Some(first));
            }
            // Require actual unambiguous physical WMO contact at both ends.
            // The sampled mesh height is metadata, not a replacement feet Z.
            let agent = navigation.ground_agent(from.map, &exact.probes)?;
            for point in [from.point, *to] {
                if stopped()
                    || !lock_recover(&self.floors)
                        .verified_support_height(&self.vmaps_dir, from.map, point, agent)
                        .is_some_and(|height| {
                            crate::vmap::FloorCache::contact_matches_pose(height, point)
                        })
                {
                    return None;
                }
            }
            points.push(*to);
            surfaces.push(Some(last));
        }
        let mut rebuilt =
            planned_route(request.current.map, request.destination, points, surfaces).ok()?;
        rebuilt.connector_prefix_len = rebuilt.points.len();
        rebuilt.replan_at_end = true;
        if rebuilt.integrity_issue().is_some()
            || !RouteCursor::tracks_connector(&rebuilt)
            || stopped()
        {
            return None;
        }
        let mut replay_support = ExactGroundSupportChain::new();
        let (rechecked, _, _, _) = self.prove_static_join_prefix_observed(
            &rebuilt,
            request,
            StaticJoinProofLimits {
                allow_connector_end: true,
                require_clear: true,
                required: segments.len(),
                preferred: segments.len(),
                cancelled: stopped,
                optional_cutoff: &|_| false,
            },
            &|_, step| step.is_none_or(|(from, to)| allowed(from, to)),
            &mut None,
            StaticJoinCapture {
                support: Some(&mut replay_support),
                ..Default::default()
            },
        )?;
        if stopped() || rechecked != segments || replay_support != *evidence {
            return None;
        }
        rebuilt.replan_at_end = false;
        tracing::trace!(
            connector_failure = "metadata_exact_support_recovered",
            points = rebuilt.points.len()
        );
        Some(rebuilt)
    }

    fn prove_local_connector_rejoin(
        &self,
        request: GroundStaticJoinRequest,
        pose: WorldPosition,
        prefix: &PlannedRoute,
        geometry: &LocalConnectorGeometry,
        stopped: &(dyn Fn() -> bool + Sync),
        allowed: &impl Fn(WorldPosition, Vec3) -> bool,
    ) -> Option<PlannedRoute> {
        let rest = self
            .plan_route_cancellable(pose, request.destination, stopped)
            .inspect_err(|error| tracing::trace!(connector_failure = "rejoin_route", ?pose, ?error))
            .ok()?;
        let first = *rest.points.first()?;
        if rest.integrity_issue().is_some()
            || (first.x - pose.point.x).hypot(first.y - pose.point.y) > INTERMEDIATE_WAYPOINT_RANGE
            || (first.z - pose.point.z).abs() > crate::vmap::FLOOR_MATCH_YARDS
        {
            tracing::trace!(connector_failure="rejoin_origin_or_integrity",?pose,?first,integrity=?rest.integrity_issue());
            return None;
        }
        let mut downstream = None;
        let (segments, end, arrived, _) = self.prove_static_join_prefix_observed(
            &rest,
            GroundStaticJoinRequest {
                current: pose,
                ..request
            },
            StaticJoinProofLimits {
                allow_connector_end: false,
                require_clear: false,
                required: 1,
                preferred: ((GROUND_PREVIEW_HORIZON_YARDS / request.maximum_step).ceil() as usize
                    + 8)
                .clamp(20, 48),
                cancelled: stopped,
                optional_cutoff: &|_| false,
            },
            &|_, step| step.is_none_or(|(from, to)| allowed(from, to)),
            &mut downstream,
            StaticJoinCapture::default(),
        )?;
        let arc = segments
            .iter()
            .map(|(from, to)| from.point.distance(*to))
            .sum::<f32>();
        // A rejoin may turn around a wall or around the side of a table;
        // projection onto the blocked raw polyline cannot prove that path
        // invalid. Reject actual retracing and re-entry of the witnessed
        // segment, not a legitimate different nearby branch.
        if stopped()
            || segments.iter().any(|(_, to)| {
                prefix.points[..prefix.points.len() - 1]
                    .iter()
                    .any(|prior| {
                        prior.distance(*to) <= LOCAL_CONNECTOR_END_RANGE
                            || (prior.distance(pose.point) > 1.5 && prior.distance(*to) < 1.0)
                    })
                    || to.distance(connector_segment_projection(
                        *to,
                        geometry.blocked.0.point,
                        geometry.blocked.1,
                    )) <= LOCAL_CONNECTOR_END_RANGE
            })
        {
            tracing::trace!(
                connector_failure = "rejoin_retrace_or_budget",
                ?pose,
                ?end,
                arc
            );
            return None;
        }
        if !arrived && arc < GROUND_PREVIEW_HORIZON_YARDS {
            // Another positively identified obstruction downstream does not
            // erase the first connector. Preserve only its proven geometry,
            // including any new Clear steps before that second obstacle.
            let blocked = downstream.or_else(|| {
                tracing::trace!(
                    connector_failure = "rejoin_no_distinct_witness",
                    ?pose,
                    ?end,
                    arc
                );
                None
            })?;
            let original = geometry.blocked;
            let distinct = blocked.0.point.distance(connector_segment_projection(
                blocked.0.point,
                original.0.point,
                original.1,
            )) >= LOCAL_CONNECTOR_CELL;
            if !distinct
                || geometry.arc(end.point).0 < geometry.blocked_arc + 1.5
                || geometry.arc(end.point).1 > 3.5
                || geometry.progress(end.point) - geometry.progress(geometry.start.point) < 1.5
            {
                tracing::trace!(
                    connector_failure = "rejoin_distinct_progress_screen",
                    ?pose,
                    ?end,
                    arc,
                    distinct
                );
                return None;
            }
            let checked = self.checked_connector_segments(
                pose,
                request.destination,
                segments,
                &rest,
                stopped,
            )?;
            let mut partial = append_local_connector_leg(prefix, checked)?;
            partial.replan_at_end = true;
            partial.exact_connector_terminal = true;
            return Some(partial);
        }
        let mut joined = prefix.clone();
        joined.corridor = None;
        joined.independent_legs = None;
        joined.pending_suffix = geometry.graph.as_ref().and_then(|graph| {
            let rest_graph = rest.corridor.as_deref()?;
            let [leg] = rest_graph else { return None };
            if prefix.points.last() != Some(&pose.point)
                || leg.requested_origin != pose.point
                || leg.requested_goal != request.destination
                || leg.map != pose.map
            {
                return None;
            }
            PendingSuffix::shared(graph, rest_graph)
        });
        *joined.surfaces.last_mut()? = *rest.surfaces.first()?;
        joined.points.extend(rest.points.into_iter().skip(1));
        joined.surfaces.extend(rest.surfaces.into_iter().skip(1));
        joined.integrity_issue().is_none().then_some(joined)
    }

    fn prove_static_join_prefix(
        &self,
        plan: &PlannedRoute,
        request: GroundStaticJoinRequest,
        limits: StaticJoinProofLimits<'_>,
        allowed: &impl Fn(&PlannedRoute, Option<(WorldPosition, Vec3)>) -> bool,
    ) -> Option<StaticJoinPrefixProof> {
        self.prove_static_join_prefix_observed(
            plan,
            request,
            limits,
            allowed,
            &mut None,
            StaticJoinCapture::default(),
        )
    }

    fn prove_static_join_prefix_observed(
        &self,
        plan: &PlannedRoute,
        request: GroundStaticJoinRequest,
        limits: StaticJoinProofLimits<'_>,
        allowed: &impl Fn(&PlannedRoute, Option<(WorldPosition, Vec3)>) -> bool,
        blocked: &mut Option<(WorldPosition, Vec3)>,
        capture: StaticJoinCapture<'_>,
    ) -> Option<StaticJoinPrefixProof> {
        let StaticJoinCapture {
            mut diagnostic,
            support: mut exact_support,
            assets: mut exact_assets,
        } = capture;
        let mut probe = self.isolated_probe(request.maximum_step);
        probe.capture_exact_assets = exact_assets.is_some();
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
                tracing::trace!(connector_failure="proof_next_step",?pose,goal=?request.destination,
                    geometry_failure=?probe.local_geometry_failure(pose),geometry=?probe.geometry_snapshot(),
                    checked_steps=segments.len());
                if let Some(diagnostic) = diagnostic.as_deref_mut() {
                    diagnostic.step_reason = Some("next_step_rejected");
                    diagnostic.step_geometry = probe.geometry_snapshot();
                    if probe.capture_exact_assets
                        && probe.local_geometry_failure(pose)
                            == Some(LocalGeometryFailureKind::GroundSupport)
                        && !(limits.cancelled)()
                    {
                        diagnostic.supported_prefix_blocker = probe
                            .capture_supported_prefix_blocker(request, pose, limits.cancelled)
                            .map(Box::new);
                    }
                }
                *blocked = probe.current_static_obstruction_segment(pose);
                let negative = blocked
                    .map(|(from, to)| {
                        (
                            GroundKnownNegativeKey {
                                kind: GroundKnownNegativeKind::StaticBlocked,
                                from,
                                to,
                            },
                            None,
                        )
                    })
                    .or_else(|| {
                        lock_recover(&probe.geometry)
                            .as_ref()?
                            .loaded_support_hole(pose)
                            .map(|(to, pair)| {
                                (
                                    GroundKnownNegativeKey {
                                        kind: GroundKnownNegativeKind::LoadedSupportHole,
                                        from: pose,
                                        to,
                                    },
                                    Some(pair),
                                )
                            })
                    });
                if let Some((key, hole_support)) = negative
                    && let Some(diagnostic) = diagnostic.as_deref_mut()
                    && let Some(assets) = lock_recover(&probe.geometry)
                        .as_ref()
                        .and_then(|e| e.exact_assets.clone())
                    && assets.current()
                {
                    diagnostic.observed_negative = Some(Box::new(GroundKnownNegative {
                        request,
                        key,
                        assets,
                        hole_support,
                    }));
                }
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
                let arrived = distance <= request.acceptable_range;
                if !segments.is_empty() && arrived {
                    return Some((segments, pose, true, 0));
                }
                if limits.allow_connector_end
                    && segments.len() >= limits.required
                    && !segments.is_empty()
                    && probe.local_connector_end_reached(pose, request.destination)
                {
                    let index = lock_recover(&probe.route).as_ref()?.index;
                    return Some((segments, pose, false, index));
                }
                return None;
            };
            if static_join_step_repeats(&points, step.next) {
                if let Some(diagnostic) = diagnostic.as_deref_mut() {
                    diagnostic.step_reason = Some("repeated_step");
                }
                return None;
            }
            let exact_positive = probe.positively_checked_ground_step(pose, step.next);
            if !exact_positive
                || (limits.require_clear
                    && !lock_recover(&probe.geometry)
                        .as_ref()
                        .is_some_and(|evidence| {
                            evidence.static_clearance == Some(StaticClearance::Clear)
                        }))
            {
                tracing::trace!(connector_failure="proof_nonpositive",?pose,next=?step.next,goal=?request.destination,
                    geometry_failure=?probe.local_geometry_failure(pose),geometry=?probe.geometry_snapshot(),
                    checked_steps=segments.len());
                if let Some(diagnostic) = diagnostic.as_deref_mut() {
                    diagnostic.step_reason = Some("nonpositive_or_not_clear");
                    diagnostic.rejected_step = Some(step.next);
                    diagnostic.rejected_step_exact_positive = Some(exact_positive);
                    diagnostic.step_geometry = probe.geometry_snapshot();
                    if limits.require_clear
                        && exact_positive
                        && lock_recover(&probe.geometry).as_ref().is_some_and(|e| {
                            e.static_clearance == Some(StaticClearance::Separating)
                        })
                    {
                        if segments.is_empty() {
                            diagnostic.separation = Some(GroundSeparationWitness { request, step });
                        }
                        if let Some(assets) = lock_recover(&probe.geometry)
                            .as_ref()
                            .and_then(|e| e.exact_assets.clone())
                            && !assets.assets.is_empty()
                        {
                            diagnostic.observed_negative = Some(Box::new(GroundKnownNegative {
                                request,
                                key: GroundKnownNegativeKey {
                                    kind: GroundKnownNegativeKind::SeparationOnly,
                                    from: pose,
                                    to: step.next,
                                },
                                assets,
                                hole_support: None,
                            }));
                        }
                    }
                }
                break;
            }
            // Unlike unavailable geometry, explicit risk denial invalidates
            // the candidate even beyond its mandatory prefix.
            if !allowed(plan, Some((pose, step.next))) {
                if let Some(diagnostic) = diagnostic.as_deref_mut() {
                    diagnostic.step_reason = Some("step_risk");
                }
                return None;
            }
            if let Some(diagnostic) = diagnostic.as_deref_mut() {
                diagnostic.checked_steps += 1;
                diagnostic.positive_arc_yards += pose.point.distance(step.next);
                diagnostic.positive_endpoint = Some(step.next);
                diagnostic.cursor_indices.push(
                    lock_recover(&probe.route)
                        .as_ref()
                        .map(|cursor| cursor.index),
                );
            }
            if let Some(chain) = exact_support.as_deref_mut() {
                let exact = if probe.strictly_clear_ground_step(pose, step.next) {
                    let guard = lock_recover(&probe.geometry);
                    guard.as_ref().and_then(|geometry| {
                        let probes = geometry.probes.clone()?;
                        let surfaces = geometry
                            .sample
                            .as_ref()?
                            .exact_surfaces
                            .iter()
                            .copied()
                            .collect::<Option<Vec<_>>>()?;
                        (probes.len() == surfaces.len())
                            .then_some(ExactGroundStepSupport { probes, surfaces })
                    })
                } else {
                    None
                };
                chain.push(exact);
            }
            if let Some(assets) = exact_assets.as_deref_mut() {
                let token = lock_recover(&probe.geometry)
                    .as_ref()?
                    .exact_assets
                    .clone()?;
                assets.push(token);
            }
            tracing::trace!(connector_failure="proof_positive_step", ?pose,
                next=?step.next, goal=?request.destination, strictly_clear=probe.strictly_clear_ground_step(pose,step.next),
                geometry=?probe.geometry_snapshot());
            points.push(step.next);
            segments.push((pose, step.next));
            pose.point = step.next;
        }
        let next_index = lock_recover(&probe.route).as_ref()?.index;
        (!(limits.cancelled)() && segments.len() >= limits.required)
            .then_some((segments, pose, false, next_index))
    }

    /// Fresh blocked edge for comparing repair attempts. Never authorizes movement.
    pub fn current_static_obstruction_segment(
        &self,
        pose: WorldPosition,
    ) -> Option<(WorldPosition, Vec3)> {
        if self.local_geometry_failure(pose) != Some(LocalGeometryFailureKind::StaticObstruction) {
            return None;
        }
        lock_recover(&self.geometry)
            .as_ref()?
            .probes
            .as_ref()?
            .last()
            .copied()
            .map(|[x, y, z]| (pose, Vec3::new(x, y, z)))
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
                .max_steps
                .is_some_and(|limit| checked_steps >= limit)
            {
                return Ok(measure(
                    distance,
                    checked_steps,
                    GroundPreviewCompletion::BudgetPartial,
                    room,
                ));
            }
            if self.local_connector_end_reached(pose, destination) {
                return Ok(measure(
                    distance,
                    checked_steps,
                    GroundPreviewCompletion::ConnectorEnd,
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
            let Some(step) = result.map_err(|error| {
                let static_obstruction = error == NavigationError::LocalGeometryBlocked
                    && self.local_geometry_failure(pose)
                        == Some(LocalGeometryFailureKind::StaticObstruction);
                let segment = static_obstruction
                    .then(|| self.current_static_obstruction_segment(pose))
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
            if let Some(steps) = options.exit_steps.as_mut() {
                if !self.positively_checked_ground_step(pose, step.next) {
                    return Err(NavigationError::LocalGeometryBlocked.into());
                }
                steps.push(step.next);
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
                    let sensor_cancelled = cancelled;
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
        let physical_height = probe
            .resolve_ground_z(projected, GroundZMode::PhysicalSupport(agent), cancelled)
            .ok()?
            .point
            .z;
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
        memo.is_some_and(|memo| self.revalidate_ground_obstruction(memo, context, origin))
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
        let revision = self.installed_route_revision();
        let guard = lock_recover(&self.geometry);
        guard.as_ref().is_some_and(|e| {
            e.map == current.map
                && e.route_revision == revision
                && e.assets_current()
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
        if sample.assess(Instant::now(), LOCAL_VISION_MAX_DROP_YARDS)
            != LocalRouteAssessment::Blocked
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
        let mut cache = lock_recover(&self.floors);
        if !cache.verifies_structural_departure(
            &self.vmaps_dir,
            current.map,
            current.point,
            landing,
            agent,
        ) || cache.clearance(&self.vmaps_dir, current.map, current.point, landing, agent)
            != StaticClearance::Clear
        {
            return None;
        }
        (sample.assess(Instant::now(), LOCAL_VISION_MAX_DROP_YARDS)
            == LocalRouteAssessment::Blocked)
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
        let work = PlanningWork::default();
        let stopped = || cancelled() || !work.take_checkpoint();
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
        lock_recover(&self.route).as_ref().is_some_and(|route| {
            route.matches(current, destination)
                && !route.connector_end_reached(current, destination)
                && !route.checked_endpoint_contact_mismatch(current, destination)
        })
    }

    pub fn local_connector_end_reached(&self, current: WorldPosition, destination: Vec3) -> bool {
        lock_recover(&self.route)
            .as_ref()
            .is_some_and(|route| route.connector_end_reached(current, destination))
    }

    /// A short residual of an explicitly installed ordinary positive horizon,
    /// not an authorization. The normal exact routed step must still pass.
    pub fn checked_horizon_endpoint_residual(
        &self,
        current: WorldPosition,
        destination: Vec3,
    ) -> Option<Vec3> {
        lock_recover(&self.route)
            .as_ref()?
            .checked_endpoint_residual(current, destination)
    }

    /// A failed checked step across a loaded support hole may have cut a
    /// previously proven corner. Try only the exact immediately skipped
    /// contact, never a nearest arbitrary point or an unknown support gap.
    pub fn checked_horizon_turn_residual_after_failure(
        &self,
        current: WorldPosition,
        destination: Vec3,
        maximum_step: f32,
        last_attempted: &mut usize,
        allowed: impl Fn(WorldPosition, Vec3) -> bool,
    ) -> Option<(CheckedTurnResidual, MovementStep)> {
        if !maximum_step.is_finite() || maximum_step <= 0. {
            return None;
        }
        let revision = self.installed_route_revision();
        let failed = {
            let guard = lock_recover(&self.geometry);
            let evidence = guard.as_ref()?;
            let probes = evidence.probes.as_ref()?;
            let samples = &evidence.sample.as_ref()?.points;
            if evidence.map != current.map
                || evidence.route_revision != revision
                || !evidence.assets_current()
                || evidence.assessment != Some(LocalRouteAssessment::Blocked)
                || !evidence
                    .static_clearance
                    .is_none_or(|clearance| clearance == StaticClearance::Unknown)
                || probes.first() != Some(&[current.point.x, current.point.y, current.point.z])
                || samples.len() < 3
                || !samples.iter().all(|sample| sample.available)
                || samples.first()?.height.is_none()
                || samples.last()?.height.is_none()
                || !samples[1..samples.len() - 1]
                    .iter()
                    .any(|sample| sample.height.is_none() && sample.polygon.is_none())
            {
                return None;
            }
            *probes.last()?
        };
        let (turn, prior, contact_surface, onward_surface) = {
            let guard = lock_recover(&self.route);
            let route = guard.as_ref()?;
            let index = route.index.checked_sub(1)?;
            if route.connector_end_policy != ConnectorEndPolicy::CheckedEndpoint
                || route.connector_prefix_len != route.points.len()
                || !route.matches(current, destination)
                || route.last_position != current.point
                || index == 0
                || index <= *last_attempted
            {
                return None;
            }
            let contact = *route.points.get(index)?;
            let onward = *route.points.get(route.index)?;
            let prior = *route.points.get(index - 1)?;
            (
                CheckedTurnResidual {
                    revision: route.revision,
                    index,
                    contact,
                    onward,
                    pre_advance: false,
                },
                prior,
                route.surfaces.get(index).copied().flatten()?,
                route.surfaces.get(route.index).copied().flatten()?,
            )
        };
        let (dx, dy) = (turn.contact.x - prior.x, turn.contact.y - prior.y);
        let (gap_x, gap_y) = (
            turn.contact.x - current.point.x,
            turn.contact.y - current.point.y,
        );
        let gap = current.point.distance(turn.contact);
        if checked_horizon_contact_matches(current.point, turn.contact)
            || gap > LOCAL_CONNECTOR_END_RANGE
            || gap > maximum_step
            || gap_x.hypot(gap_y) < ROUTED_WAYPOINT_CONTACT_EPSILON
            || dx.hypot(dy) < 0.001
            || dx * gap_x + dy * gap_y <= 0.
        {
            return None;
        }
        // Evidence must describe this exact outgoing direction and loaded
        // support loss, not an older unrelated step from the same position.
        let (ex, ey) = (
            turn.onward.x - current.point.x,
            turn.onward.y - current.point.y,
        );
        let (fx, fy) = (failed[0] - current.point.x, failed[1] - current.point.y);
        let run = ex.hypot(ey);
        if run < 0.001
            || ex * fx + ey * fy <= 0.
            || (ex * fy - ey * fx).abs() / run > ROUTED_WAYPOINT_CONTACT_EPSILON
            || fx.hypot(fy) > run + ROUTED_WAYPOINT_CONTACT_EPSILON
        {
            return None;
        }
        // Reserve the exact attempted contact before any optional proof.
        // Even a rejected support/risk check cannot re-probe this index.
        *last_attempted = turn.index;
        let navigation = self.navigation.as_ref()?;
        let xyz = |p: Vec3| [p.x, p.y, p.z];
        navigation.exact_own_ground_surface_current(contact_surface, xyz(current.point))?;
        navigation.exact_own_ground_surface_current(contact_surface, xyz(turn.contact))?;
        navigation.exact_own_ground_surface_current(onward_surface, xyz(turn.onward))?;
        let reached = WorldPosition {
            point: turn.contact,
            ..current
        };
        let step = |from: WorldPosition, to: Vec3| MovementStep {
            next: to,
            ground_heights: None,
            remaining: from.point.distance(to),
            remaining_basis: RouteDistanceBasis::ThreeD,
            remaining_target: to,
        };
        if !allowed(current, turn.contact) || !allowed(reached, turn.onward) {
            return None;
        }
        // First check original onward and residual on an isolated probe, so a
        // failed optional recovery cannot overwrite the actual failed evidence.
        let probe = self.isolated_probe(0.7);
        probe
            .validate_local_geometry(navigation, reached, step(reached, turn.onward))
            .ok()?;
        if !probe.strictly_clear_ground_step(reached, turn.onward) {
            return None;
        }
        let residual = step(current, turn.contact);
        probe
            .validate_local_geometry(navigation, current, residual)
            .ok()?;
        if !probe.strictly_clear_ground_step(current, turn.contact) {
            return None;
        }
        // Install only the actual residual's fresh, exact geometry evidence.
        // Cursor is already at the original next point; do not rewind it.
        if self.installed_route_revision() != Some(turn.revision) {
            return None;
        }
        self.validate_local_geometry(navigation, current, residual)
            .ok()?;
        self.strictly_clear_ground_step(current, turn.contact)
            .then_some((turn, residual))
    }

    /// Identify the exact contact the ordinary cursor has intentionally not
    /// skipped. The normal grounded step executor remains the authority.
    pub fn checked_horizon_proactive_turn_contact(
        &self,
        current: WorldPosition,
        destination: Vec3,
    ) -> Option<CheckedTurnResidual> {
        let guard = lock_recover(&self.route);
        let route = guard.as_ref()?;
        if route.destination != destination || !route.matches(current, destination) {
            return None;
        }
        let contact = route.near_exact_intermediate_contact(current.point)?;
        route
            .intermediate_forward_gap(current.point, contact)
            .then_some(CheckedTurnResidual {
                revision: route.revision,
                index: route.index,
                contact,
                onward: *route.points.get(route.index + 1)?,
                pre_advance: true,
            })
    }

    pub fn checked_horizon_turn_contact_matches(
        &self,
        current: WorldPosition,
        destination: Vec3,
        turn: CheckedTurnResidual,
        dispatched: Vec3,
    ) -> bool {
        if !checked_horizon_contact_matches(dispatched, turn.contact)
            || !checked_horizon_contact_matches(current.point, dispatched)
        {
            return false;
        }
        let surface = {
            let guard = lock_recover(&self.route);
            let Some(route) = guard.as_ref() else {
                return false;
            };
            if route.connector_end_policy != ConnectorEndPolicy::CheckedEndpoint
                || route.revision != turn.revision
                || !route.matches(current, destination)
                || route.index != turn.index + usize::from(!turn.pre_advance)
                || (turn.pre_advance
                    && (route.destination != destination
                        || !route.exact_intermediate_contact_required()))
                || route.points.get(turn.index) != Some(&turn.contact)
                || route.points.get(turn.index + 1) != Some(&turn.onward)
                || !checked_horizon_contact_matches(current.point, turn.contact)
            {
                return false;
            }
            route.surfaces.get(turn.index).copied().flatten()
        };
        // A pre-advance contact uses the exact surface from its normal
        // dispatched Clear step, not the broader route metadata projection.
        let surface = if turn.pre_advance {
            self.observed_step_support_surface(WorldPosition {
                point: dispatched,
                ..current
            })
        } else {
            surface
        };
        surface.is_some_and(|surface| {
            self.navigation.as_ref().is_some_and(|navigation| {
                navigation
                    .exact_own_ground_surface_current(
                        surface,
                        [current.point.x, current.point.y, current.point.z],
                    )
                    .is_some()
            })
        })
    }

    /// Do not turn a corrected past-terminal or vertically mismatched pose
    /// back into a residual leg. Replan the unchanged goal from actual contact.
    pub fn checked_horizon_endpoint_needs_replan(
        &self,
        current: WorldPosition,
        destination: Vec3,
    ) -> bool {
        lock_recover(&self.route).as_ref().is_some_and(|route| {
            route.checked_endpoint_contact_mismatch(current, destination)
                || (route.destination == destination
                    && route.matches(current, destination)
                    && route
                        .near_exact_intermediate_contact(current.point)
                        .is_some_and(|contact| {
                            !route.intermediate_forward_gap(current.point, contact)
                        }))
        })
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
        self.local_vision_context_for_survey(current, destination, false)
    }

    /// Independent world-space surveys face the accepted actor, not the
    /// mutable route chord. Anchored surveys retain the matching cursor heading.
    pub fn local_vision_context_for_survey(
        &self,
        current: WorldPosition,
        destination: Vec3,
        independent: bool,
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
        if independent {
            return current
                .orientation
                .is_finite()
                .then_some((current.orientation, revision));
        }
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
        self.sample_local_vision_evidence(current, facing, route_revision)
            .map(|(frame, _)| frame)
    }

    /// Route-independent survey with bounded source identities for compatible
    /// healthy rollover retention. Unknown cells stay unknown.
    pub fn sample_independent_local_vision(
        &self,
        current: WorldPosition,
        facing: f32,
    ) -> Option<(LocalVisionFrame, Option<VisionAssetEvidence>)> {
        self.sample_local_vision_evidence(current, facing, None)
    }

    fn sample_local_vision_evidence(
        &self,
        current: WorldPosition,
        facing: f32,
        route_revision: Option<u64>,
    ) -> Option<(LocalVisionFrame, Option<VisionAssetEvidence>)> {
        self.sample_local_vision_subset(current, facing, route_revision, None, &|| false)
    }

    /// Single sparse rear-oriented advisory scan. The actor's observed yaw
    /// remains unchanged; the independent survey axis is not a turn request.
    /// At most nine near rays through six yards, using the ordinary radii,
    /// asset, floor, grade and swept-body checks.
    pub fn sample_supplemental_local_vision(
        &self,
        current: WorldPosition,
        destination: Vec3,
        exclude: &dyn Fn(Vec3) -> bool,
        stop: &dyn Fn() -> bool,
    ) -> Option<(LocalVisionFrame, Option<VisionAssetEvidence>)> {
        if !current.orientation.is_finite() || !destination.is_finite() || stop() {
            return None;
        }
        let (facing, selected) =
            crate::detour::supplemental_vision_mask(current, destination, exclude)?;
        self.sample_local_vision_subset(current, facing, None, Some(&selected), stop)
    }

    fn sample_local_vision_subset(
        &self,
        current: WorldPosition,
        facing: f32,
        route_revision: Option<u64>,
        selected: Option<&[bool]>,
        stop: &dyn Fn() -> bool,
    ) -> Option<(LocalVisionFrame, Option<VisionAssetEvidence>)> {
        if stop() {
            return None;
        }
        let sampled_at = Instant::now();
        let navigation = self.navigation.as_ref()?;
        let points = local_vision_points(current, facing)?;
        // Release the cursor lock before loading any geometry.
        let route_positions = self.local_vision_route_positions(current, route_revision)?;
        let probes: Vec<_> = points
            .iter()
            .enumerate()
            .filter(|(index, _)| selected.is_none_or(|mask| mask[*index]))
            .map(|(_, point)| SurfaceProbe {
                point: *point,
                // Raw terrain cannot establish the floor of a bridge,
                // basement, or multilevel interior. The navmesh sensor is
                // advisory, and an unsupported origin yields unknown.
                raw_terrain_height: None,
                route_height: nearby_route_height(*point, &route_positions),
                previous: None,
            })
            .collect();
        let (surfaces, mesh_assets) =
            navigation.surface_candidates_with_assets(current.map, &probes);
        if stop() {
            return None;
        }
        let surfaces = if let Some(mask) = selected {
            let mut sampled = surfaces.into_iter();
            points
                .iter()
                .enumerate()
                .map(|(index, point)| {
                    if mask[index] {
                        sampled.next()
                    } else {
                        Some(crate::detour::SurfaceObservation {
                            point: *point,
                            available: false,
                            raw_terrain_height: None,
                            reference_height: current.point.z,
                            reference_source: crate::detour::SurfaceReference::WorkerPosition,
                            previous: None,
                            selected: None,
                            selection_changed: None,
                            candidates: Vec::new(),
                            candidate_count: 0,
                            truncated: false,
                            world_geometry_verified: false,
                        })
                    }
                })
                .collect::<Option<Vec<_>>>()?
        } else {
            surfaces
        };
        let mut source = Some(VisionAssetEvidence {
            origin_surface: None,
            assets: Default::default(),
        });
        if let Some(token) = source.as_mut()
            && !mesh_assets.is_some_and(|assets| token.collect(assets))
        {
            source = None;
        }
        let mut collect = |used: std::collections::BTreeMap<_, _>| {
            if let Some(token) = source.as_mut()
                && !token.collect(used)
            {
                source = None;
            }
        };
        // Anchor the sweep to the actual feet, even when the MMAP plane is
        // within its ordinary origin tolerance. That tolerance is not a slope.
        let verified_contact = surfaces.first().and_then(|surface| {
            let mesh_z = crate::detour::observed_ground_height(surface)?;
            let agent = navigation.ground_agent(
                current.map,
                &[[current.point.x, current.point.y, current.point.z]],
            )?;
            let mut cache = self.floors.try_lock().ok()?;
            self.survey_ground_contact(
                &mut cache,
                current,
                Vec3 {
                    z: mesh_z,
                    ..current.point
                },
                current.point,
                agent,
                &mut collect,
            )
            .filter(|&z| crate::vmap::FloorCache::contact_matches_pose(z, current.point))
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
        // the deterministic advisory probe limit is reached.
        {
            use crate::detour::{VISION_COLUMNS, VisionCell, VisionOriginSupport};
            // MMAP continuity is checked separately in from_observations. Without
            // matching physical support at the feet, do not claim a physical
            // obstruction or opening from the raw mesh. Far probes remain independent.
            let physical_origin = frame.physical_anchor_z;
            if physical_origin.is_none() {
                if frame.surface_anchor_z.is_some() {
                    frame.origin_support = VisionOriginSupport::OffsetUnverified;
                }
                frame.cells.fill([VisionCell::Unknown; VISION_COLUMNS]);
                frame.ground_heights.fill([None; VISION_COLUMNS]);
                frame.surface_anchor_z = None;
            }
            // Keep mesh support cells for the range diagnostics, but never mix
            // an unprobed mesh height into a near contact profile. Far samples
            // remain independent mesh-only observations with no body clearance.
            for heights in frame
                .ground_heights
                .iter_mut()
                .take(crate::detour::VISION_NEAR_ROWS)
            {
                heights.fill(None);
            }
            frame.drop_ahead = false;
            let mut last_contact = [Vec3 {
                z: physical_origin.unwrap_or(current.point.z),
                ..current.point
            }; VISION_COLUMNS];
            let mut columns: Vec<_> = (0..VISION_COLUMNS).collect();
            columns.sort_by_key(|&col| {
                // Exact front and both side axes get the first close probes.
                let center = VISION_COLUMNS / 2;
                (
                    match col {
                        c if c == center => 0,
                        c if c == 0 || c == VISION_COLUMNS - 1 => 1,
                        _ => 2,
                    },
                    col.abs_diff(center),
                )
            });
            let mut probes_used = 0;
            'rows: for row in 0..crate::detour::VISION_NEAR_ROWS {
                for &column in &columns {
                    if stop() {
                        return None;
                    }
                    if probes_used >= crate::detour::VISION_COLLISION_PROBE_LIMIT {
                        break 'rows;
                    }
                    let mesh_break = frame.cells[row][column] == VisionCell::UnsafeDrop;
                    if (!mesh_break && frame.cells[row][column] != VisionCell::Clear)
                        || (row > 0
                            && !matches!(
                                frame.static_clearance[row - 1][column],
                                StaticClearance::Clear | StaticClearance::Separating
                            ))
                    {
                        continue;
                    }
                    let index = crate::detour::vision_probe_index(row, column);
                    let Some(height) = crate::detour::observed_ground_height(&surfaces[index])
                    else {
                        continue;
                    };
                    let p = points[index];
                    let mut to = Vec3::new(p[0], p[1], height);
                    let from = last_contact[column];
                    // The grade compares physical contacts. Sweep the first body
                    // from the actual observed pose, not a virtual support plane.
                    let body_from = if row == 0 { current.point } else { from };
                    let Some(agent) = navigation
                        .ground_agent(current.map, &[[from.x, from.y, from.z], [to.x, to.y, to.z]])
                    else {
                        continue;
                    };
                    // Do not retain the advisory cache across cells. If an
                    // execution check owns it, leave the remaining cells unknown.
                    let Ok(mut cache) = self.floors.try_lock() else {
                        break 'rows;
                    };
                    probes_used += 1;
                    let Some(contact) = self.survey_ground_contact(
                        &mut cache,
                        WorldPosition {
                            point: body_from,
                            ..current
                        },
                        to,
                        to,
                        agent,
                        &mut collect,
                    ) else {
                        frame.cells[row][column] = VisionCell::Unknown;
                        frame.ground_heights[row][column] = None;
                        continue;
                    };
                    to.z = contact;
                    frame.ground_heights[row][column] = Some(contact);
                    if !agent.supports_grade(from, to) {
                        frame.cells[row][column] = VisionCell::UnsafeDrop;
                        if to.z < from.z
                            && (VISION_COLUMNS / 2 - 1..=VISION_COLUMNS / 2 + 1).contains(&column)
                        {
                            frame.drop_ahead = true;
                        }
                        continue;
                    }
                    if mesh_break {
                        // Matching physical grade does not bridge a broken mesh.
                        frame.cells[row][column] = VisionCell::Unknown;
                        frame.ground_heights[row][column] = None;
                        continue;
                    }
                    let (value, used) = cache.with_asset_evidence(|cache| {
                        cache.clearance(&self.vmaps_dir, current.map, body_from, to, agent)
                    });
                    collect(used);
                    frame.static_clearance[row][column] = value;
                    last_contact[column] = to;
                }
            }
        }
        // A mesh jump without verified physical endpoints is not a physical lip.
        for (cells, heights) in frame
            .cells
            .iter_mut()
            .zip(&frame.ground_heights)
            .take(crate::detour::VISION_NEAR_ROWS)
        {
            for (cell, height) in cells.iter_mut().zip(heights) {
                if *cell == crate::detour::VisionCell::UnsafeDrop && height.is_none() {
                    *cell = crate::detour::VisionCell::Unknown;
                }
            }
        }
        frame.refresh_support_clearance();
        if let Some(token) = source.as_mut()
            && matches!(
                frame.origin_support,
                crate::detour::VisionOriginSupport::Navmesh
                    | crate::detour::VisionOriginSupport::VerifiedContact
            )
        {
            token.origin_surface = surfaces
                .first()
                .and_then(|surface| surface.selected_candidate())
                .map(|candidate| candidate.identity);
        }
        if route_revision.is_some() && self.installed_route_revision() != route_revision {
            return None;
        }
        let source = source.filter(VisionAssetEvidence::current);
        frame.assets = source.clone();
        Some((frame, source))
    }

    /// Use the same resolver as routed execution, but refuse incomplete model
    /// coverage, an ambiguous floor, or an uncorroborated route reference.
    fn survey_ground_contact(
        &self,
        cache: &mut crate::vmap::FloorCache,
        from: WorldPosition,
        mesh: Vec3,
        floor_probe: Vec3,
        agent: crate::vmap::GroundAgent,
        collect: &mut impl FnMut(
            std::collections::BTreeMap<std::path::PathBuf, crate::terrain::AssetIdentity>,
        ),
    ) -> Option<f32> {
        let (floor, used) = cache.with_asset_evidence(|cache| {
            cache.verified_support_sample(&self.vmaps_dir, from.map, floor_probe, agent)
        });
        collect(used);
        let floor = floor?;
        let mut terrain_at = |point: Vec3| {
            let (height, path, identity) = self
                .terrain
                .observed_ground_height(from.map, point.x, point.y)?;
            collect([(path, identity)].into());
            Some(height)
        };
        let terrain = terrain_at(mesh);
        let (z, evidence) =
            self.select_ground_contact(from, mesh, Some(agent), floor, terrain, || {
                terrain_at(from.point)
            });
        let witnessed = match evidence {
            GroundZEvidence::VmapSupport => floor == Some(z),
            GroundZEvidence::TerrainRefinement => terrain == Some(z),
            _ => false,
        };
        (witnessed && (mesh.z - z).abs() <= crate::vmap::FLOOR_MATCH_YARDS).then_some(z)
    }

    /// Accept an authored waypoint only when MMAP projects it onto a nearby
    /// ground polygon without materially changing its position.
    pub fn validate_grounded_waypoint(
        &self,
        position: WorldPosition,
    ) -> Result<(), NavigationError> {
        self.resolve_ground_z(position, GroundZMode::AuthoredWaypoint, &|| false)
            .map(|_| ())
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
        let resolved =
            self.resolve_ground_z(position, GroundZMode::ProjectedWaypoint, cancelled)?;
        Ok(WorldPosition {
            point: resolved.point,
            ..position
        })
    }

    /// A map marker supplies XY only. Seed from terrain rather than
    /// treating missing Z as sea level, then require ordinary MMAP grounding.
    /// This is a search hint, not evidence of an indoor floor or an action target.
    pub fn project_grounded_map_marker(
        &self,
        position: WorldPosition,
    ) -> Result<WorldPosition, NavigationError> {
        let resolved = self.resolve_ground_z(position, GroundZMode::MapMarker, &|| false)?;
        Ok(WorldPosition {
            point: resolved.point,
            ..position
        })
    }

    fn resolve_ground_z(
        &self,
        mut position: WorldPosition,
        mode: GroundZMode<'_>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<ResolvedGroundZ, NavigationError> {
        if cancelled() {
            return Err(NavigationError::RoutePlanningCancelled);
        }
        match mode {
            GroundZMode::TerrainOnly => {
                let z =
                    self.terrain
                        .ground_height(position.map, position.point.x, position.point.y)?;
                Ok(ResolvedGroundZ {
                    point: Vec3 {
                        z,
                        ..position.point
                    },
                    reference_z: position.point.z,
                    evidence: GroundZEvidence::Terrain,
                })
            }
            GroundZMode::PhysicalSupport(agent) => {
                let floor = lock_recover(&self.floors).support_height(
                    &self.vmaps_dir,
                    position.map,
                    position.point,
                    agent,
                );
                let (z, evidence) = if let Some(z) = floor {
                    (z, GroundZEvidence::VmapSupport)
                } else {
                    let height = self
                        .terrain
                        .ground_height(position.map, position.point.x, position.point.y)
                        .ok()
                        .filter(|height| {
                            (height - position.point.z).abs() <= crate::vmap::FLOOR_MATCH_YARDS
                        })
                        .ok_or(NavigationError::LocalGeometryUnknown)?;
                    (height, GroundZEvidence::TerrainRefinement)
                };
                Ok(ResolvedGroundZ {
                    point: Vec3 {
                        z,
                        ..position.point
                    },
                    reference_z: position.point.z,
                    evidence,
                })
            }
            GroundZMode::RoutedContact {
                current,
                navigation,
                route_reference,
            } => {
                if let Some((waypoint, surfaces)) = route_reference {
                    let expected_z = route_segment_height(current.point, waypoint, position.point);
                    let probe = [position.point.x, position.point.y, expected_z];
                    let best = navigation.and_then(|navigation| {
                        surfaces
                            .into_iter()
                            .flatten()
                            .filter_map(|surface| {
                                navigation.height_on_route_surface(surface, probe)
                            })
                            .min_by(|a, b| {
                                (a - expected_z).abs().total_cmp(&(b - expected_z).abs())
                            })
                    });
                    position.point.z = if (position.point.x - waypoint.x)
                        .hypot(position.point.y - waypoint.y)
                        < ROUTED_WAYPOINT_CONTACT_EPSILON
                    {
                        waypoint.z
                    } else {
                        best.unwrap_or(expected_z)
                    };
                }
                let (z, evidence) =
                    self.resolve_contact_ground_z(current, position.point, navigation);
                Ok(ResolvedGroundZ {
                    point: Vec3 {
                        z,
                        ..position.point
                    },
                    reference_z: position.point.z,
                    evidence,
                })
            }
            GroundZMode::AuthoredWaypoint
            | GroundZMode::ProjectedWaypoint
            | GroundZMode::MapMarker => {
                if matches!(mode, GroundZMode::MapMarker) {
                    position.point.z = self.terrain.ground_height(
                        position.map,
                        position.point.x,
                        position.point.y,
                    )?;
                }
                let strict = matches!(mode, GroundZMode::AuthoredWaypoint);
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
                if (projected[0] - position.point.x).hypot(projected[1] - position.point.y) > 1.0
                    || (strict && (projected[2] - position.point.z).abs() > 1.0)
                {
                    return Err(NavigationError::ProjectionTooFar);
                }
                let samples = [[projected[0], projected[1], projected[2]]];
                let surface = if strict {
                    navigation.route_surfaces(position.map, &samples)
                } else {
                    navigation.route_surfaces_cancellable(position.map, &samples, cancelled)?
                }
                .into_iter()
                .next()
                .flatten()
                .ok_or(NavigationError::MissingRouteSurface)?;
                if surface.kind != crate::detour::SurfaceKind::Ground {
                    return Err(NavigationError::NonGroundSurface);
                }
                Ok(ResolvedGroundZ {
                    point: Vec3::new(projected[0], projected[1], projected[2]),
                    reference_z: position.point.z,
                    evidence: GroundZEvidence::MeshProjection,
                })
            }
        }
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

    /// Rank openings by existing loaded route topology; actual route/step
    /// validation still owns all movement decisions.
    pub fn rank_goal_openings(
        &self,
        current: WorldPosition,
        destination: Vec3,
        acceptable_range: f32,
        retained_route: Option<&PlannedRoute>,
        candidates: &[Vec3],
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Vec<crate::detour::GoalOpeningTopology> {
        use crate::detour::{GoalConnection, GoalOpeningTopology};
        let retained_goal = retained_route
            .filter(|route| {
                route.map == current.map && route.destination == destination && !route.replan_at_end
            })
            .and_then(|route| {
                route
                    .points
                    .last()
                    .copied()
                    .zip(route.surfaces.last().copied().flatten())
            })
            .filter(|(point, surface)| {
                point.distance(destination) <= acceptable_range
                    && surface.kind == crate::detour::SurfaceKind::Ground
            });
        let mut ranked = self.navigation.as_ref().map_or_else(
            || {
                candidates
                    .iter()
                    .take(8)
                    .map(|&point| GoalOpeningTopology {
                        point,
                        connection: GoalConnection::Unknown,
                        connected_route_cost: None,
                        reason: "navigation_unavailable",
                    })
                    .collect()
            },
            |nav| {
                nav.goal_opening_topology(
                    current.map,
                    destination,
                    acceptable_range,
                    retained_goal,
                    candidates,
                    cancelled,
                )
            },
        );
        GoalOpeningTopology::rank(&mut ranked);
        tracing::debug!(
            map = current.map,
            ?destination,
            ?acceptable_range,
            ?ranked,
            "goal-connected opening ranking"
        );
        ranked
    }

    /// Prospective strict support proof for a later common directed suffix.
    /// No actor receipt/progress or route permission. The caller separately
    /// establishes the concrete incumbent blocker and current risk/history.
    pub fn projected_suffix_rejoin(
        &self,
        request: GroundStaticJoinRequest,
        old: &CheckedGroundHorizon,
        next: &CheckedGroundHorizon,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Option<DirectedSuffixJoinProof> {
        self.projected_suffix_rejoin_inner(request, old, next, stop, true)
    }

    fn projected_suffix_rejoin_inner(
        &self,
        request: GroundStaticJoinRequest,
        old: &CheckedGroundHorizon,
        next: &CheckedGroundHorizon,
        stop: &(dyn Fn() -> bool + Sync),
        physical: bool,
    ) -> Option<DirectedSuffixJoinProof> {
        let nav = self.navigation.as_ref()?;
        let old_request = old.observation.request;
        if !same_ground_candidate_request(old_request, request) {
            return None;
        }
        let old_observed =
            GroundCandidateObservation::from_checked(old_request, Some(old), None, false);
        let next_observed =
            GroundCandidateObservation::from_checked(request, Some(next), None, false);
        if stop()
            || old_observed.checked_strips == 0
            || next_observed.checked_strips < 2
            || !matches!(
                next_observed.continuation,
                GroundObservedContinuation::PositiveTail | GroundObservedContinuation::Arrived
            )
        {
            return None;
        }
        let old_legs = old.segment.directed_corridor()?;
        let next_legs = next.segment.directed_corridor()?;
        if old_legs.last()?.goal != next_legs.last()?.goal
            || old_legs.last()?.requested_goal != request.destination
            || next_legs.last()?.requested_goal != request.destination
            || !old_legs.iter().chain(next_legs).all(|c| c.assets_current())
        {
            return None;
        }
        let a = old_legs.iter().flat_map(|l| &l.edges).collect::<Vec<_>>();
        let b = next_legs.iter().flat_map(|l| &l.edges).collect::<Vec<_>>();
        let common = a
            .iter()
            .rev()
            .zip(b.iter().rev())
            .take_while(|(a, b)| {
                a.from == b.from
                    && a.to == b.to
                    && a.boundary == b.boundary
                    && a.estimated_weighted_cost == b.estimated_weighted_cost
            })
            .count();
        if common == 0 {
            return None;
        }
        let mut terminal = old;
        for _ in 1..old_observed.checked_strips {
            if !terminal.captured_assets_current() {
                return None;
            }
            terminal = terminal.prepared.as_deref()?;
        }
        if !terminal.captured_assets_current() {
            return None;
        }
        let support = terminal
            .observation
            .directed_support
            .as_ref()?
            .last()?
            .as_ref()?;
        if support.probes.last()
            != Some(&[
                terminal.endpoint.point.x,
                terminal.endpoint.point.y,
                terminal.endpoint.point.z,
            ])
        {
            return None;
        }
        let old_support = *support.surfaces.last()?;
        if physical
            && !nav.exact_ground_support_current(
                request.current.map,
                &[*support.probes.last()?],
                &[old_support],
                &|| stop(),
            )
        {
            return None;
        }
        let old_occurrences = a
            .iter()
            .enumerate()
            .filter(|(_, edge)| edge.from.matches_checked(old_support))
            .map(|(i, _)| i)
            .collect::<Vec<_>>();
        let [old_occurrence] = old_occurrences.as_slice() else {
            return None;
        };
        let mut current = next;
        for strip in 0..next_observed.checked_strips {
            if stop() || !current.captured_assets_current() {
                return None;
            }
            let supports = current.observation.directed_support.as_ref()?;
            if supports.len() != current.segment.points.len().saturating_sub(1) {
                return None;
            }
            if strip + 1 == next_observed.checked_strips {
                break;
            }
            for (step, support) in supports.iter().enumerate() {
                if stop() {
                    return None;
                }
                let Some(support) = support else { continue };
                let [from, to] = [
                    current.segment.points[step],
                    current.segment.points[step + 1],
                ];
                if support.probes.first() != Some(&[from.x, from.y, from.z])
                    || support.probes.last() != Some(&[to.x, to.y, to.z])
                {
                    continue;
                }
                let (Some(first), Some(last)) = (
                    support.surfaces.first().copied(),
                    support.surfaces.last().copied(),
                ) else {
                    continue;
                };
                let occurrences = b
                    .iter()
                    .enumerate()
                    .filter(|(_, edge)| {
                        edge.from.matches_checked(first) && edge.to.matches_checked(last)
                    })
                    .map(|(i, _)| i)
                    .collect::<Vec<_>>();
                let [index] = occurrences.as_slice() else {
                    continue;
                };
                if *index < b.len() - common {
                    continue;
                }
                let original = a.len() - common + (*index - (b.len() - common));
                if original <= *old_occurrence {
                    continue;
                }
                let edge = b[*index];
                let Some(boundary) = edge.boundary else {
                    continue;
                };
                let mut entered = false;
                if !support.surfaces.iter().all(|s| {
                    if edge.to.matches_checked(*s) {
                        entered = true;
                        true
                    } else {
                        !entered && edge.from.matches_checked(*s)
                    }
                }) {
                    continue;
                }
                let [p, q] = boundary;
                let side = |r: Vec3| (q.x - p.x) * (r.y - p.y) - (q.y - p.y) * (r.x - p.x);
                if (side(from) * side(to)).partial_cmp(&0.) != Some(std::cmp::Ordering::Less)
                    || !crosses_exact_ground_portal(
                        &[
                            WorldPosition {
                                point: from,
                                ..request.current
                            },
                            WorldPosition {
                                point: to,
                                ..request.current
                            },
                        ],
                        boundary,
                    )
                    || (physical
                        && !nav.exact_ground_support_current(
                            request.current.map,
                            &[[from.x, from.y, from.z], [to.x, to.y, to.z]],
                            &[first, last],
                            &|| stop(),
                        ))
                {
                    continue;
                }
                // The next independent strictly positive strip must stay
                // on the same directed suffix. Match actual captured support
                // step order, not the raw path's expected polygon.
                let onward = (|| {
                    let mut occurrence = *index + 1;
                    let successor = current.prepared.as_deref()?;
                    for (leg, begin) in [(current, step + 1), (successor, 0)] {
                        let chain = leg.observation.directed_support.as_ref()?;
                        if chain.len() != leg.segment.points.len().saturating_sub(1) {
                            return None;
                        }
                        if begin == 0
                            && (chain.is_empty()
                                || leg.segment.points.first() != Some(&current.endpoint.point))
                        {
                            return None;
                        }
                        for (i, sample) in chain.iter().enumerate().skip(begin) {
                            if stop() {
                                return None;
                            }
                            let sample = sample.as_ref()?;
                            let (from, to) = (leg.segment.points[i], leg.segment.points[i + 1]);
                            if sample.probes.first() != Some(&[from.x, from.y, from.z])
                                || sample.probes.last() != Some(&[to.x, to.y, to.z])
                            {
                                return None;
                            }
                            let first = *sample.surfaces.first()?;
                            let last = *sample.surfaces.last()?;
                            let surface = b
                                .get(occurrence)
                                .map(|e| &e.from)
                                .unwrap_or(&next_legs.last()?.goal);
                            if !surface.matches_checked(first) {
                                return None;
                            }
                            if surface.matches_checked(last) {
                                if !sample.surfaces.iter().all(|s| surface.matches_checked(*s)) {
                                    return None;
                                }
                                continue;
                            }
                            let next_edge = b.get(occurrence)?;
                            let boundary = next_edge.boundary?;
                            let mut entered = false;
                            if !next_edge.to.matches_checked(last)
                                || !sample.surfaces.iter().all(|s| {
                                    if next_edge.to.matches_checked(*s) {
                                        entered = true;
                                        true
                                    } else {
                                        !entered && next_edge.from.matches_checked(*s)
                                    }
                                })
                            {
                                return None;
                            }
                            let [p, q] = boundary;
                            let side =
                                |r: Vec3| (q.x - p.x) * (r.y - p.y) - (q.y - p.y) * (r.x - p.x);
                            if (side(from) * side(to)).partial_cmp(&0.)
                                != Some(std::cmp::Ordering::Less)
                                || !crosses_exact_ground_portal(
                                    &[
                                        WorldPosition {
                                            point: from,
                                            ..request.current
                                        },
                                        WorldPosition {
                                            point: to,
                                            ..request.current
                                        },
                                    ],
                                    boundary,
                                )
                                || (physical
                                    && !nav.exact_ground_support_current(
                                        request.current.map,
                                        &[[from.x, from.y, from.z], [to.x, to.y, to.z]],
                                        &[first, last],
                                        &|| stop(),
                                    ))
                            {
                                return None;
                            }
                            occurrence += 1;
                        }
                    }
                    Some((occurrence, successor.endpoint.point))
                })();
                let Some((onward_occurrence, onward_endpoint)) = onward else {
                    continue;
                };
                let mut successor = current.prepared.as_deref()?;
                for i in strip + 1..next_observed.checked_strips {
                    if stop() || !successor.captured_assets_current() {
                        return None;
                    }
                    if i + 1 < next_observed.checked_strips {
                        successor = successor.prepared.as_deref()?;
                    }
                }
                let remaining = a[original + 1..]
                    .iter()
                    .try_fold(0.0f32, |sum, e| Some(sum + e.estimated_weighted_cost?))?;
                if !remaining.is_finite()
                    || !old_legs.iter().chain(next_legs).all(|c| c.assets_current())
                {
                    return None;
                }
                return Some(DirectedSuffixJoinProof {
                    incumbent_terminal_occurrence: *old_occurrence,
                    incumbent_rejoin_occurrence: original,
                    candidate_rejoin_occurrence: *index,
                    common_suffix_edges: common,
                    edge: edge.clone(),
                    crossing: [from, to],
                    strip,
                    step,
                    onward_occurrence,
                    onward_endpoint,
                    independent_successor_strips: next_observed.checked_strips - strip - 1,
                    remaining_graph_cost: remaining,
                });
            }
            current = current.prepared.as_deref()?;
        }
        None
    }

    pub fn diagnostic_projected_suffix_rejoin(
        &self,
        request: GroundStaticJoinRequest,
        old: &CheckedGroundHorizon,
        next: &CheckedGroundHorizon,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Option<serde_json::Value> {
        self.projected_suffix_rejoin(request, old, next, stop)
            .map(|proof| proof.summary())
    }

    pub fn revalidate_directed_admission(
        &self,
        horizon: &CheckedGroundHorizon,
        context: GroundPreviewContext,
        actual: WorldPosition,
    ) -> bool {
        let Some(admission) = horizon.observation.directed_admission.as_ref() else {
            return true;
        };
        let request = GroundStaticJoinRequest {
            context,
            current: actual,
            ..horizon.observation.request
        };
        let incumbent = &*admission.incumbent;
        let old_request = incumbent.observation.request;
        let old =
            GroundCandidateObservation::from_checked(old_request, Some(incumbent), None, false)
                .continuation;
        if !matches!(old,GroundObservedContinuation::KnownNegative(key) if matches!(key.kind,GroundKnownNegativeKind::LoadedSupportHole | GroundKnownNegativeKind::SeparationOnly))
            || !same_ground_candidate_request(old_request, request)
        {
            return false;
        }
        let next = GroundCandidateObservation::from_checked(request, Some(horizon), None, false)
            .continuation;
        // Worker already independently revalidated the exact physical
        // terminal chord and crossing under current tokens. Existing lane
        // actual first rebase recaptured its support. Do not run future
        // physical sweeps synchronously at the reached seam.
        self.candidate_continuation_assets_current(old_request, incumbent, old)
            && self.candidate_continuation_assets_current(request, horizon, next)
            && self.projected_suffix_rejoin_inner(request, incumbent, horizon, &|| false, false)
                == Some(admission.relation.clone())
            && self.candidate_continuation_assets_current(old_request, incumbent, old)
            && self.candidate_continuation_assets_current(request, horizon, next)
    }

    // Diagnostic only: no production selection caller. Current exact loaded
    // support hole and bounded ordered later portal contacts. The contacts
    // are advisory and must receive independent strict approach proof.
    pub fn diagnostic_later_portal_contacts_after_loaded_hole(
        &self,
        corridor: &crate::detour::DirectedCorridor,
        from: WorldPosition,
        to: Vec3,
        maximum_step: f32,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Option<Vec<(usize, WorldPosition)>> {
        let nav = self.navigation.as_ref()?;
        if stop() || !corridor.assets_current() || from.map != corridor.map {
            return None;
        }
        let mut assets = VisionAssetEvidence {
            origin_surface: None,
            assets: Default::default(),
        };
        let probe = self.isolated_probe(maximum_step);
        if probe.validate_local_geometry_capture(
            nav,
            from,
            MovementStep {
                next: to,
                ground_heights: None,
                remaining: 0.,
                remaining_basis: RouteDistanceBasis::ThreeD,
                remaining_target: to,
            },
            Some(&mut assets),
        ) != Err(NavigationError::LocalGeometryBlocked)
        {
            return None;
        }
        let (failed, pair) = lock_recover(&probe.geometry)
            .as_ref()?
            .loaded_support_hole(from)?;
        if failed != to || !assets.current() || stop() {
            return None;
        }
        self.later_portal_contacts(corridor, pair, &assets, stop)
    }

    /// Use covered player observations first. A survey at the checked future
    /// seam is worker-local and must never update the player's vision cache.
    pub fn separation_openings(
        &self,
        key: GroundKnownNegativeKey,
        seam: WorldPosition,
        player: WorldPosition,
        frame: Option<&(LocalVisionFrame, f32)>,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> (Vec<Vec3>, bool) {
        if stop()
            || key.kind != GroundKnownNegativeKind::SeparationOnly
            || key.from.map != seam.map
            || player.map != seam.map
        {
            return (Vec::new(), false);
        }
        let covered = |frame: &LocalVisionFrame, origin, facing, openings: Vec<Vec3>| {
            let now = Instant::now();
            let mut points = openings
                .into_iter()
                .filter(|via| {
                    frame
                        .assess_covered_route(now, origin, facing, seam, &[seam.point, *via])
                        .is_some_and(|s| s.supported > 0 && !s.has_adverse_support())
                })
                .collect::<Vec<_>>();
            // Prefer openings with lateral separation from the rejected
            // chord. Keep every covered opening, including a retreat.
            let lateral = |via: &Vec3| {
                ((key.to.x - key.from.point.x) * (via.y - key.from.point.y)
                    - (key.to.y - key.from.point.y) * (via.x - key.from.point.x))
                    .abs()
            };
            points.sort_by(|a, b| lateral(b).total_cmp(&lateral(a)));
            points.truncate(4);
            points
        };
        if let Some((frame, facing)) = frame {
            let points = covered(frame, player, *facing, frame.verified_opening_candidates());
            if !points.is_empty() {
                return (points, false);
            }
        }
        if stop() {
            return (Vec::new(), false);
        }
        let facing = (key.to.y - seam.point.y).atan2(key.to.x - seam.point.x);
        // A full breadth-first sweep can spend every body probe at the first
        // two yards. For this fresh separation survey retain the central ray
        // and contiguous bands around the ordinary opening rays on both sides.
        // Cover the normal six-yard opening depth within the same probe cap.
        use crate::detour::{
            VISION_COLLISION_PROBE_LIMIT, VISION_COLUMNS, VISION_NEAR_RADII, vision_probe_index,
        };
        let depth = VISION_NEAR_RADII.partition_point(|&r| r <= 6.);
        let per_side = (VISION_COLLISION_PROBE_LIMIT / depth - 1) / 2;
        let center = VISION_COLUMNS / 2;
        let mut selected = vec![false; local_vision_points(seam, facing).map_or(0, |p| p.len())];
        if selected.is_empty() {
            return (Vec::new(), false);
        }
        selected[0] = true;
        for row in 0..depth {
            for column in 0..VISION_COLUMNS {
                let offset = column.abs_diff(center);
                if offset == 0 || (2..2 + per_side).contains(&offset) {
                    selected[vision_probe_index(row, column)] = true;
                }
            }
        }
        let points = self
            .sample_local_vision_subset(seam, facing, None, Some(&selected), &stop)
            .filter(|(_, assets)| !stop() && assets.as_ref().is_some_and(|a| a.current()))
            .map(|(frame, _)| {
                // Rank by clearance from the rejected chord before limiting
                // the list. Every endpoint needs an adjacent verified ray.
                let openings = frame
                    .connected_corridors()
                    .into_iter()
                    .filter_map(|hint| hint.samples.last().copied())
                    .collect();
                covered(&frame, seam, facing, openings)
            })
            .unwrap_or_default();
        (points, true)
    }

    /// Advisory detours around one rejected chord. These points carry no
    /// floor, clearance or corridor authority until independently checked.
    pub fn separation_flanks(key: GroundKnownNegativeKey) -> Vec<Vec3> {
        let p = key.from.point;
        let (dx, dy) = (key.to.x - p.x, key.to.y - p.y);
        let length = dx.hypot(dy);
        if key.kind != GroundKnownNegativeKind::SeparationOnly
            || !length.is_finite()
            || length == 0.
            || !p.z.is_finite()
            || !key.to.z.is_finite()
        {
            return Vec::new();
        }
        [LOCAL_CONNECTOR_CELL, -LOCAL_CONNECTOR_CELL]
            .map(|offset| Vec3::new(p.x - dy / length * offset, p.y + dx / length * offset, p.z))
            .to_vec()
    }

    /// Advisory finite portal-side contacts for a current retained separation
    /// obstruction. The exact old terminal is independently revalidated, and
    /// both named own-ground sides must prove the same reciprocal current edge.
    /// Returned contacts are planner inputs, not actor crossing evidence.
    pub fn separation_portal_normal_contacts(
        &self,
        request: GroundStaticJoinRequest,
        old: &CheckedGroundHorizon,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Option<Vec<Vec3>> {
        let observed = GroundCandidateObservation::from_checked(request, Some(old), None, false);
        let GroundObservedContinuation::KnownNegative(key) = observed.continuation else {
            return None;
        };
        if key.kind != GroundKnownNegativeKind::SeparationOnly {
            return None;
        }
        let mut current = old.clone();
        if !self.revalidate_candidate_continuation(
            request,
            &mut current,
            observed.continuation,
            stop,
        ) {
            return None;
        }
        let mut terminal = &current;
        for _ in 1..observed.checked_strips {
            terminal = terminal.prepared.as_deref()?;
        }
        let support = terminal
            .observation
            .directed_support
            .as_ref()?
            .last()?
            .as_ref()?;
        let owner = *support.surfaces.last()?;
        let xyz = |p: Vec3| [p.x, p.y, p.z];
        if support.probes.last() != Some(&xyz(key.from.point)) {
            return None;
        }
        let nav = self.navigation.as_ref()?;
        nav.exact_own_ground_surface_current(owner, xyz(key.from.point))?;
        let graphs = current.segment.directed_corridor()?;
        let found = graphs
            .iter()
            .flat_map(|g| {
                g.edges
                    .iter()
                    .filter(|e| e.from.matches_checked(owner))
                    .map(move |e| (g, e))
            })
            .collect::<Vec<_>>();
        let [(graph, edge)] = found.as_slice() else {
            return None;
        };
        if graph.map != request.current.map
            || !graph.assets_current()
            || graph.requested_goal != request.destination
        {
            return None;
        }
        let boundary = edge.boundary?;
        let pair = [
            edge.from.diagnostic_route_reference(boundary[0].z),
            edge.to.diagnostic_route_reference(boundary[1].z),
        ];
        let radius = [edge.from.agent[0], edge.to.agent[0]];
        if !radius.iter().all(|r| r.is_finite() && *r > 0.) {
            return None;
        }
        let mut out = Vec::new();
        for fraction in PORTAL_CONTACT_FRACTIONS {
            if stop() {
                return None;
            }
            for (_, portal) in
                nav.cached_corridor_portals_at_fraction(graph.map, &[pair], fraction, stop)
            {
                if !(portal.boundary == boundary || portal.boundary == [boundary[1], boundary[0]])
                    || !portal
                        .assets
                        .iter()
                        .all(|(p, id)| crate::asset::metadata_identity(p) == Some(*id))
                    || !portal.sides.iter().zip(pair).all(|(p, s)| {
                        nav.exact_own_ground_surface_current(s, xyz(p.point))
                            .is_some()
                    })
                {
                    continue;
                }
                let [a, b] = portal.boundary;
                let dx = b.x - a.x;
                let dy = b.y - a.y;
                let length = dx.hypot(dy);
                if !length.is_finite() || length <= 0. {
                    continue;
                }
                let nx = -dy / length;
                let ny = dx / length;
                let midpoint = Vec3::new(
                    a.x + dx * fraction,
                    a.y + dy * fraction,
                    a.z + (b.z - a.z) * fraction,
                );
                let signed = |p: Vec3| (p.x - midpoint.x) * nx + (p.y - midpoint.y) * ny;
                let sides = portal.sides.map(|p| signed(p.point));
                if !sides.iter().all(|v| v.is_finite() && *v != 0.)
                    || sides[0].is_sign_positive() == sides[1].is_sign_positive()
                {
                    continue;
                }
                for (depth, scale) in [1., 1.5, 2.].into_iter().enumerate() {
                    for side in 0..2 {
                        if stop() {
                            return None;
                        }
                        let signed_offset = sides[side].signum() * radius[side] * scale;
                        let mut point = Vec3::new(
                            midpoint.x + nx * signed_offset,
                            midpoint.y + ny * signed_offset,
                            midpoint.z,
                        );
                        let Some(own) =
                            nav.exact_own_ground_surface_current(pair[side], xyz(point))
                        else {
                            continue;
                        };
                        // Use the named mesh height as a route hint only. The
                        // ordinary strict worker independently checks body,
                        // ground, grade, and actual rebase before movement.
                        point.z = own.height;
                        if nav
                            .exact_own_ground_surface_current(own, xyz(point))
                            .is_none()
                        {
                            continue;
                        }
                        out.push((depth, side, point));
                    }
                }
            }
        }
        if stop()
            || !graph.assets_current()
            || !self.candidate_continuation_assets_current(request, &current, observed.continuation)
        {
            return None;
        }
        // One nearest source-side footprint per distinct fraction before
        // other radii/sides. Stable ties retain the original interval order.
        out.sort_by_key(|(depth, side, _)| (*depth, *side));
        let mut contacts = Vec::new();
        for (_, _, point) in out {
            if !contacts.contains(&point) {
                contacts.push(point);
            }
        }
        Some(contacts)
    }

    pub fn directed_loaded_hole_portals(
        &self,
        old: &CheckedGroundHorizon,
        request: GroundStaticJoinRequest,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Option<Vec<(usize, WorldPosition)>> {
        let observation = GroundCandidateObservation::from_checked(request, Some(old), None, false);
        if !matches!(observation.continuation,GroundObservedContinuation::KnownNegative(key)if key.kind==GroundKnownNegativeKind::LoadedSupportHole)
            || !self.candidate_continuation_assets_current(request, old, observation.continuation)
        {
            return None;
        }
        let mut terminal = old;
        for _ in 1..observation.checked_strips {
            terminal = terminal.prepared.as_deref()?;
        }
        let negative = terminal.observation.negative.as_ref()?;
        let pair = negative.hole_support?;
        let legs = old.segment.directed_corridor()?;
        // Require one exact occurrence across all original route legs.
        let mut matches = legs.iter().filter(|leg| {
            leg.edges
                .iter()
                .any(|e| e.from.matches_checked(pair[0]) && e.to.matches_checked(pair[1]))
        });
        let corridor = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        self.later_portal_contacts(corridor, pair, &negative.assets, stop)
    }

    fn later_portal_contacts(
        &self,
        corridor: &crate::detour::DirectedCorridor,
        [a, b]: [RouteSurface; 2],
        assets: &VisionAssetEvidence,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Option<Vec<(usize, WorldPosition)>> {
        let nav = self.navigation.as_ref()?;
        if stop() || !assets.current() || !corridor.assets_current() {
            return None;
        }
        let matches = corridor
            .edges
            .iter()
            .enumerate()
            .filter(|(_, e)| e.from.matches_checked(a) && e.to.matches_checked(b))
            .map(|(i, _)| i)
            .collect::<Vec<_>>();
        let [blocker] = matches.as_slice() else {
            return Some(Vec::new());
        };
        let indexed_pairs = corridor
            .edges
            .iter()
            .enumerate()
            .skip(blocker + 1)
            .take(4)
            .filter_map(|(index, edge)| {
                let points = edge.boundary?;
                Some((
                    index,
                    [
                        edge.from.diagnostic_route_reference(points[0].z),
                        edge.to.diagnostic_route_reference(points[1].z),
                    ],
                ))
            })
            .collect::<Vec<_>>();
        let pairs = indexed_pairs.iter().map(|(_, p)| *p).collect::<Vec<_>>();
        let mut contacts = Vec::new();
        for (relative, portal) in nav.cached_corridor_portals(corridor.map, &pairs, stop) {
            if stop() || !assets.current() || !corridor.assets_current() {
                break;
            }
            let index = indexed_pairs[relative].0;
            let Some(expected) = corridor.edges.get(index).and_then(|e| e.boundary) else {
                continue;
            };
            if expected != portal.boundary && expected != [portal.boundary[1], portal.boundary[0]] {
                continue;
            }
            let pair = pairs[relative];
            let point = portal.sides[1];
            let [x, y, z] = [point.point.x, point.point.y, point.point.z];
            if nav
                .exact_own_ground_surface_current(pair[1], [x, y, z])
                .is_some()
                && portal.assets.iter().all(|(path, identity)| {
                    crate::asset::metadata_identity(path) == Some(*identity)
                })
            {
                contacts.push((index, point));
            }
        }
        Some(contacts)
    }

    /// Current supported-body obstruction and unique outgoing portal from
    /// the published ordinary graph. Samples are own-floor advice only.
    pub fn supported_prefix_body_guide(
        &self,
        request: GroundStaticJoinRequest,
        incumbent: &CheckedGroundHorizon,
        blocker: &SupportedPrefixBlocker,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Option<BodyAvoidanceGuide> {
        if stop() || !self.revalidate_supported_prefix_blocker(request, blocker.from, blocker, stop)
        {
            return None;
        }
        let observed =
            GroundCandidateObservation::from_checked(request, Some(incumbent), None, false);
        let GroundObservedContinuation::KnownNegative(key) = observed.continuation else {
            return None;
        };
        if key.kind != GroundKnownNegativeKind::SeparationOnly
            || !self.candidate_continuation_assets_current(
                request,
                incumbent,
                observed.continuation,
            )
        {
            return None;
        }
        let nav = self.navigation.as_ref()?;
        let owner = *blocker.support.first()?;
        let xyz = |p: Vec3| [p.x, p.y, p.z];
        nav.exact_own_ground_surface_current(owner, xyz(blocker.from.point))?;
        nav.exact_own_ground_surface_current(owner, xyz(key.from.point))?;
        let corridor = incumbent.segment.corridor.clone()?;
        let occurrences = corridor
            .iter()
            .enumerate()
            .flat_map(|(g, c)| {
                c.edges
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| e.from.matches_checked(owner))
                    .map(move |(i, _)| (g, i))
            })
            .collect::<Vec<_>>();
        let [(graph_index, occurrence)] = occurrences.as_slice() else {
            return None;
        };
        let graph = corridor.get(*graph_index)?;
        if !graph.assets_current()
            || graph.requested_goal != request.destination
            || graph.map != request.current.map
        {
            return None;
        }
        let edge = graph.edges.get(*occurrence)?;
        let boundary = edge.boundary?;
        let pair = [
            edge.from.diagnostic_route_reference(boundary[0].z),
            edge.to.diagnostic_route_reference(boundary[1].z),
        ];
        let mut contacts = Vec::new();
        for fraction in PORTAL_CONTACT_FRACTIONS {
            if stop() {
                return None;
            }
            let candidate = nav
                .cached_corridor_portals_at_fraction(graph.map, &[pair], fraction, stop)
                .into_iter()
                .find(|(_, p)| p.boundary == boundary || p.boundary == [boundary[1], boundary[0]]);
            let Some((_, portal)) = candidate else {
                continue;
            };
            if portal.sides.iter().zip(pair).all(|(pose, surface)| {
                nav.exact_own_ground_surface_current(surface, xyz(pose.point))
                    .is_some()
            }) && portal
                .assets
                .iter()
                .all(|(p, i)| crate::asset::metadata_identity(p) == Some(*i))
                && !contacts.contains(&portal.sides)
            {
                contacts.push(portal.sides);
            }
        }
        if contacts.is_empty() {
            return None;
        }
        contacts.sort_by(|a, b| {
            blocker
                .from
                .point
                .distance(a[0].point)
                .total_cmp(&blocker.from.point.distance(b[0].point))
        });
        let next = graph.edges.get(occurrence + 1)?;
        let next_boundary = next.boundary?;
        let next_pair = [
            next.from.diagnostic_route_reference(next_boundary[0].z),
            next.to.diagnostic_route_reference(next_boundary[1].z),
        ];
        let (_, next_portal) = nav
            .cached_corridor_portals(graph.map, &[next_pair], stop)
            .into_iter()
            .find(|(_, p)| {
                p.boundary == next_boundary || p.boundary == [next_boundary[1], next_boundary[0]]
            })?;
        let next_contact = next_portal.sides[1];
        nav.exact_own_ground_surface_current(next_pair[1], xyz(next_contact.point))?;
        if stop()
            || !graph.assets_current()
            || !blocker.assets.current()
            || !next_portal
                .assets
                .iter()
                .all(|(p, i)| crate::asset::metadata_identity(p) == Some(*i))
        {
            return None;
        }
        Some(BodyAvoidanceGuide {
            request,
            blocker: blocker.clone(),
            owner,
            corridor,
            graph_index: *graph_index,
            occurrence: *occurrence,
            contacts,
            next_contact,
        })
    }

    // Validate an actual sampled finite directed transition in this exact
    // original graph. No whole-polygon blocker or inferred actor crossing.
    fn body_portal_crossing(
        &self,
        graph: &crate::detour::DirectedCorridor,
        from: WorldPosition,
        to: WorldPosition,
        support: &[RouteSurface],
        stopped: &(dyn Fn() -> bool + Sync),
    ) -> Option<(usize, VisionAssetEvidence)> {
        if stopped() || !graph.assets_current() {
            return None;
        }
        let a = *support.first()?;
        let b = *support.last()?;
        if a.identity == b.identity {
            return None;
        }
        let matches = graph
            .edges
            .iter()
            .enumerate()
            .filter(|(_, e)| e.from.matches_checked(a) && e.to.matches_checked(b))
            .collect::<Vec<_>>();
        let [(index, edge)] = matches.as_slice() else {
            return None;
        };
        let boundary = edge.boundary?;
        let mut entered = false;
        if !support.iter().all(|s| {
            if edge.to.matches_checked(*s) {
                entered = true;
                true
            } else {
                !entered && edge.from.matches_checked(*s)
            }
        }) {
            return None;
        }
        let [p, q] = boundary;
        let side = |r: Vec3| (q.x - p.x) * (r.y - p.y) - (q.y - p.y) * (r.x - p.x);
        if (side(from.point) * side(to.point)).partial_cmp(&0.) != Some(std::cmp::Ordering::Less)
            || !crosses_exact_ground_portal(&[from, to], boundary)
        {
            return None;
        }
        let nav = self.navigation.as_ref()?;
        let (_, portal) = nav
            .cached_corridor_portals(graph.map, &[[a, b]], stopped)
            .into_iter()
            .find(|(_, p)| p.boundary == boundary || p.boundary == [boundary[1], boundary[0]])?;
        let xyz = |p: Vec3| [p.x, p.y, p.z];
        nav.exact_own_ground_surface_current(a, xyz(from.point))?;
        nav.exact_own_ground_surface_current(b, xyz(to.point))?;
        let assets = VisionAssetEvidence::from_exact_assets(portal.assets)?;
        (assets.current() && graph.assets_current() && !stopped()).then_some((*index, assets))
    }

    /// Generate one normal local routed step from current exact own support.
    /// The raw two-point reference is only a local contact suggestion;
    /// the existing full MMAP/VMAP/grade/body checker remains authority.
    pub fn supported_prefix_body_contact(
        &self,
        guide: &BodyAvoidanceGuide,
        from: WorldPosition,
        source: RouteSurface,
        target: Vec3,
        maximum_step: f32,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Option<BodyAvoidanceContact> {
        if stop()
            || !guide.assets_current()
            || from.map != guide.request.current.map
            || !maximum_step.is_finite()
            || maximum_step <= 0.
            || maximum_step > guide.request.maximum_step.min(0.7)
        {
            return None;
        }
        let nav = self.navigation.as_ref()?;
        let graph = guide.graph()?;
        let xyz = |p: Vec3| [p.x, p.y, p.z];
        let source = nav.exact_own_ground_surface_current(source, xyz(from.point))?;
        let mut refs = vec![source];
        for edge in &graph.edges {
            if edge.from.matches_checked(source) && edge.boundary.is_some() {
                let reference = edge.to.diagnostic_route_reference(target.z);
                if !refs.iter().any(|r| r.identity == reference.identity) {
                    refs.push(reference);
                }
            }
        }
        let refs = refs
            .into_iter()
            .filter_map(|r| nav.exact_own_ground_surface_current(r, xyz(target)))
            .collect::<Vec<_>>();
        let [destination] = refs.as_slice() else {
            return None;
        };
        let waypoint = Vec3 {
            z: destination.height,
            ..target
        };
        let mut probe = self.isolated_probe(maximum_step);
        probe.capture_exact_assets = true;
        let plan = planned_route(
            from.map,
            waypoint,
            vec![from.point, waypoint],
            vec![Some(source), Some(*destination)],
        )
        .ok()?;
        probe.install_route(plan, from.point);
        let step = probe
            .next_step_with_3d_arrival(from, waypoint, 0.05, LocomotionMode::Ground, true)
            .ok()??;
        if stop()
            || !probe.strictly_clear_ground_step(from, step.next)
            || from.point.distance(step.next) > maximum_step
            || step.next == from.point
        {
            return None;
        }
        let next = WorldPosition {
            point: step.next,
            orientation: (step.next.y - from.point.y).atan2(step.next.x - from.point.x),
            ..from
        };
        let geometry = lock_recover(&probe.geometry);
        let e = geometry.as_ref()?;
        let mut assets = e.exact_assets.as_ref()?.clone();
        let samples = e
            .sample
            .as_ref()?
            .exact_surfaces
            .iter()
            .copied()
            .collect::<Option<Vec<_>>>()?;
        let first = nav.exact_own_ground_surface_current(*samples.first()?, xyz(from.point))?;
        let last = nav.exact_own_ground_surface_current(*samples.last()?, xyz(next.point))?;
        if first.identity != source.identity {
            return None;
        }
        let crossed = if first.identity == last.identity {
            if samples.iter().any(|s| s.identity != first.identity) {
                return None;
            }
            None
        } else {
            let (index, portal) = self.body_portal_crossing(graph, from, next, &samples, stop)?;
            if !assets.collect(portal.assets) {
                return None;
            }
            Some(index)
        };
        if stop() || !assets.current() {
            return None;
        }
        Some(BodyAvoidanceContact {
            from,
            endpoint: next,
            first,
            surface: last,
            assets,
            crossed,
        })
    }

    /// Normal checked executable local strip from independent positive
    /// contacts. Re-prove the actual normal strip and its finite crossing.
    pub fn checked_supported_prefix_body_strip(
        &self,
        guide: &BodyAvoidanceGuide,
        contacts: &[BodyAvoidanceContact],
        stop: &(dyn Fn() -> bool + Sync),
        allowed: impl Fn(WorldPosition, Vec3) -> bool,
    ) -> Option<BodyAvoidanceStrip> {
        if stop() || !guide.assets_current() || contacts.is_empty() {
            return None;
        }
        let nav = self.navigation.as_ref()?;
        let request = GroundStaticJoinRequest {
            current: guide.origin(),
            ..guide.request
        };
        let mut points = vec![request.current.point];
        let mut surfaces = Vec::new();
        let mut assets = guide.blocker.assets.clone();
        let mut arc = 0.;
        for contact in contacts {
            if stop()
                || points.last() != Some(&contact.from.point)
                || contact.from.map != request.current.map
                || !contact.assets.current()
                || !allowed(contact.from, contact.endpoint.point)
                || !assets.collect(contact.assets.assets.iter().map(|(p, i)| (p.clone(), *i)))
            {
                return None;
            }
            if surfaces.last().is_some_and(|s| *s != Some(contact.first)) {
                return None;
            }
            if surfaces.is_empty() {
                surfaces.push(Some(contact.first));
            }
            surfaces.push(Some(contact.surface));
            points.push(contact.endpoint.point);
            arc += contact.from.point.distance(contact.endpoint.point);
            if !arc.is_finite() || arc > 10. {
                return None;
            }
        }
        let endpoint = *points.last()?;
        let mut raw =
            planned_route(request.current.map, request.destination, points, surfaces).ok()?;
        raw.connector_prefix_len = raw.points.len();
        raw.replan_at_end = true;
        let mut diagnostic = GroundHorizonDiagnostic::default();
        let horizon = self.checked_ground_horizon_observed_inner(
            &raw,
            request,
            stop,
            &allowed,
            &mut diagnostic,
            true,
        )?;
        if horizon.endpoint.point != endpoint
            || horizon.continuation_hint.is_some()
            || !horizon.captured_assets_current()
            || !assets.collect(horizon.assets.assets.iter().map(|(p, i)| (p.clone(), *i)))
        {
            return None;
        }
        let support = horizon.observation.directed_support.as_ref()?;
        if support.len() != horizon.segment.points.len().saturating_sub(1) {
            return None;
        }
        let mut crossing = None;
        for (i, exact) in support.iter().enumerate() {
            if stop() {
                return None;
            }
            let exact = exact.as_ref()?;
            let from = horizon.segment.points[i];
            let to = horizon.segment.points[i + 1];
            if exact.probes.first() != Some(&[from.x, from.y, from.z])
                || exact.probes.last() != Some(&[to.x, to.y, to.z])
                || !nav.exact_ground_support_current(
                    request.current.map,
                    &exact.probes,
                    &exact.surfaces,
                    stop,
                )
            {
                return None;
            }
            let from = WorldPosition {
                point: from,
                ..request.current
            };
            let to = WorldPosition {
                point: to,
                ..request.current
            };
            if let Some((index, portal)) =
                self.body_portal_crossing(guide.graph()?, from, to, &exact.surfaces, stop)
                && index == guide.occurrence
            {
                if crossing.is_some() || i + 1 >= support.len() || !assets.collect(portal.assets) {
                    return None;
                }
                crossing = Some([from.point, to.point]);
            }
        }
        let crossing = crossing?;
        if !assets.current() || stop() {
            return None;
        }
        Some(BodyAvoidanceStrip {
            horizon,
            assets,
            occurrence: guide.occurrence,
            graph_index: guide.graph_index,
            crossing,
        })
    }

    /// Bind the exact local avoidance to the normal prepared candidate.
    /// Before actual adoption all captured evidence must still be current.
    pub fn bind_localized_body_avoidance(
        &self,
        candidate: &mut CheckedGroundHorizon,
        guide: &BodyAvoidanceGuide,
        strip: &BodyAvoidanceStrip,
        incumbent: &CheckedGroundHorizon,
        onward: &CheckedGroundHorizon,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> bool {
        let request = guide.request;
        let current = || -> Option<VisionAssetEvidence> {
            if stop()
                || !guide.assets_current()
                || strip.occurrence != guide.occurrence
                || strip.graph_index != guide.graph_index
                || !self.revalidate_supported_prefix_blocker(
                    request,
                    guide.origin(),
                    &guide.blocker,
                    stop,
                )
            {
                return None;
            }
            let old =
                GroundCandidateObservation::from_checked(request, Some(incumbent), None, false);
            if !matches!(old.continuation,GroundObservedContinuation::KnownNegative(key) if key.kind==GroundKnownNegativeKind::SeparationOnly)
                || !self.candidate_continuation_assets_current(request, incumbent, old.continuation)
            {
                return None;
            }
            let observed =
                GroundCandidateObservation::from_checked(request, Some(candidate), None, false);
            if observed.checked_strips < 3
                || observed.checked_strips > 4
                || observed.continuation != GroundObservedContinuation::PositiveTail
                || !self.candidate_continuation_assets_current(
                    request,
                    candidate,
                    observed.continuation,
                )
            {
                return None;
            }
            let mut leg = &*candidate;
            let mut matched = 0;
            for i in 0..observed.checked_strips {
                if leg.segment.same_admission_candidate(&strip.horizon.segment) {
                    let next = leg.prepared.as_deref()?;
                    if !next.segment.same_admission_candidate(&onward.segment) {
                        return None;
                    }
                    matched += 1;
                }
                if i + 1 < observed.checked_strips {
                    leg = leg.prepared.as_deref()?;
                }
            }
            if matched != 1 {
                return None;
            }
            let mut assets = strip.assets.clone();
            for root in [&*candidate, incumbent, onward] {
                let mut leg = root;
                loop {
                    if stop()
                        || !leg.assets.current()
                        || !assets.collect(leg.assets.assets.iter().map(|(p, i)| (p.clone(), *i)))
                    {
                        return None;
                    }
                    if let Some(next) = leg.prepared.as_deref() {
                        leg = next;
                    } else {
                        break;
                    }
                }
            }
            (assets.current() && !stop()).then_some(assets)
        };
        let Some(assets) = current() else {
            return false;
        };
        candidate.observation.body_avoidance = Some(Box::new(LocalizedBodyAvoidanceAdmission {
            request,
            assets,
            graph_index: strip.graph_index,
            occurrence: strip.occurrence,
            crossing: strip.crossing,
            stitch: None,
        }));
        true
    }

    pub fn localized_body_avoidance_current(
        &self,
        horizon: &CheckedGroundHorizon,
        context: GroundPreviewContext,
        actual: WorldPosition,
    ) -> bool {
        let Some(request) = horizon.localized_body_avoidance_request(context, actual) else {
            return false;
        };
        self.candidate_continuation_assets_current(
            request,
            horizon,
            GroundObservedContinuation::PositiveTail,
        ) && horizon
            .observation
            .body_avoidance
            .as_ref()
            .is_some_and(|p| p.assets.current())
    }

    // exact advisory relation only. Both complete strict first proofs
    // remain under the original request; no actor occurrence/admission.
    pub fn stage_distinct_separation(
        &self,
        request: GroundStaticJoinRequest,
        old: &CheckedGroundHorizon,
        candidate: &CheckedGroundHorizon,
        stopped: &(dyn Fn() -> bool + Sync),
    ) -> Option<(
        VisionAssetEvidence,
        Vec<usize>,
        crate::detour::SurfaceIdentity,
    )> {
        let a = GroundCandidateObservation::from_checked(request, Some(old), None, false);
        let b = GroundCandidateObservation::from_checked(request, Some(candidate), None, false);
        let (
            GroundObservedContinuation::KnownNegative(old_key),
            GroundObservedContinuation::KnownNegative(new_key),
        ) = (a.continuation, b.continuation)
        else {
            return None;
        };
        if stopped()
            || old_key.kind != GroundKnownNegativeKind::SeparationOnly
            || new_key.kind != GroundKnownNegativeKind::SeparationOnly
            || old_key.from == new_key.from
            || !self.candidate_continuation_assets_current(request, old, a.continuation)
            || !self.candidate_continuation_assets_current(request, candidate, b.continuation)
        {
            return None;
        }
        let mut old_terminal = old;
        for _ in 1..a.checked_strips {
            old_terminal = old_terminal.prepared.as_deref()?;
        }
        let old_support = old_terminal
            .observation
            .directed_support
            .as_ref()?
            .last()?
            .as_ref()?;
        let owner = *old_support.surfaces.last()?;
        if old_support.probes.last()
            != Some(&[
                old_key.from.point.x,
                old_key.from.point.y,
                old_key.from.point.z,
            ])
        {
            return None;
        }
        let mut candidate_terminal = candidate;
        for _ in 1..b.checked_strips {
            candidate_terminal = candidate_terminal.prepared.as_deref()?;
        }
        let candidate_support = candidate_terminal
            .observation
            .directed_support
            .as_ref()?
            .last()?
            .as_ref()?;
        let terminal_owner = *candidate_support.surfaces.last()?;
        if terminal_owner.identity == owner.identity
            || candidate_support.probes.last()
                != Some(&[
                    new_key.from.point.x,
                    new_key.from.point.y,
                    new_key.from.point.z,
                ])
        {
            return None;
        }
        let graphs = old.segment.directed_corridor()?;
        let found = graphs
            .iter()
            .flat_map(|g| {
                g.edges
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| e.from.matches_checked(owner))
                    .map(move |(i, _)| (g, i))
            })
            .collect::<Vec<_>>();
        let [(graph, index)] = found.as_slice() else {
            return None;
        };
        if graph.requested_goal != request.destination || !graph.assets_current() {
            return None;
        }
        let mut leg = candidate;
        let mut entered: Option<VisionAssetEvidence> = None;
        let mut observed_edges = Vec::new();
        for _ in 0..b.checked_strips {
            let exact = leg.observation.directed_support.as_ref()?;
            for (i, support) in exact.iter().enumerate() {
                if stopped() {
                    return None;
                }
                let support = support.as_ref()?;
                let from = WorldPosition {
                    point: leg.segment.points[i],
                    ..request.current
                };
                let to = WorldPosition {
                    point: leg.segment.points[i + 1],
                    ..request.current
                };
                if let Some((i, assets)) =
                    self.body_portal_crossing(graph, from, to, &support.surfaces, stopped)
                {
                    if observed_edges.last().is_some_and(|old| *old >= i) {
                        return None;
                    }
                    observed_edges.push(i);
                    if i == *index {
                        if entered.is_some() {
                            return None;
                        }
                        entered = Some(assets);
                    } else if i > *index
                        && let Some(token) = entered.as_mut()
                        && !token.include_current_survey(&assets)
                    {
                        return None;
                    }
                }
            }
            if let Some(next) = leg.prepared.as_deref() {
                leg = next;
            } else {
                break;
            }
        }
        let nav = self.navigation.as_ref()?;
        nav.exact_own_ground_surface_current(
            terminal_owner,
            [
                new_key.from.point.x,
                new_key.from.point.y,
                new_key.from.point.z,
            ],
        )?;
        entered
            .filter(|token| token.current() && !stopped())
            .map(|token| (token, observed_edges, terminal_owner.identity))
    }

    // offline normal routed contact: no actor or installed route authority.
    pub fn checked_surface_contact(
        &self,
        from: WorldPosition,
        target: Vec3,
        cap: f32,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Option<(
        WorldPosition,
        VisionAssetEvidence,
        Vec<crate::detour::SurfaceIdentity>,
        RouteSurface,
        RouteSurface,
    )> {
        if stop() || !cap.is_finite() || cap <= 0. || cap > 0.7 {
            return None;
        }
        let mut probe = self.isolated_probe(cap);
        probe.capture_exact_assets = true;
        let raw = probe.plan_route_cancellable(from, target, stop).ok()?;
        if stop() || raw.integrity_issue().is_some() {
            return None;
        }
        probe.install_route(raw, from.point);
        let step = probe
            .next_step_with_3d_arrival(from, target, 0.05, LocomotionMode::Ground, true)
            .ok()??;
        if stop()
            || from.point.distance(step.next) > cap + 0.0001
            || step.next == from.point
            || !probe.strictly_clear_ground_step(from, step.next)
        {
            return None;
        }
        let nav = probe.navigation.as_ref()?;
        let geometry = lock_recover(&probe.geometry);
        let e = geometry.as_ref()?;
        let mut assets = e.exact_assets.as_ref()?.clone();
        let samples = &e.sample.as_ref()?.exact_surfaces;
        let probes = e.probes.as_ref()?;
        if samples.len() != probes.len() {
            return None;
        }
        let own = samples
            .iter()
            .zip(probes)
            .map(|(surface, p)| nav.exact_own_ground_surface_current((*surface)?, *p))
            .collect::<Option<Vec<_>>>()?;
        let mut names = Vec::new();
        for (i, s) in own.iter().enumerate() {
            if names.last() == Some(&s.identity) {
                continue;
            }
            if i > 0 {
                let prior = own[i - 1];
                let a = Vec3::new(probes[i - 1][0], probes[i - 1][1], probes[i - 1][2]);
                let b = Vec3::new(probes[i][0], probes[i][1], probes[i][2]);
                let mut portals = nav
                    .cached_corridor_portals(from.map, &[[prior, *s]], stop)
                    .into_iter()
                    .filter(|(_, p)| {
                        let [u, v] = p.boundary;
                        let signed =
                            |p: Vec3| (v.x - u.x) * (p.y - u.y) - (v.y - u.y) * (p.x - u.x);
                        signed(a) * signed(b) < 0.
                            && crosses_exact_ground_portal(
                                &[
                                    WorldPosition { point: a, ..from },
                                    WorldPosition { point: b, ..from },
                                ],
                                p.boundary,
                            )
                    });
                let (_, portal) = portals.next()?;
                if portals.next().is_some() || !assets.collect(portal.assets) {
                    return None;
                }
            }
            names.push(s.identity);
        }
        if !assets.current() || stop() {
            return None;
        }
        Some((
            WorldPosition {
                point: step.next,
                orientation: (step.next.y - from.point.y).atan2(step.next.x - from.point.x),
                ..from
            },
            assets,
            names,
            *own.first()?,
            *own.last()?,
        ))
    }

    pub fn stage_merge_assets(
        &self,
        first: &CheckedGroundHorizon,
        relation: &VisionAssetEvidence,
        install: &VisionAssetEvidence,
        stitch: Option<&GroundCursorStitchProof>,
    ) -> Option<VisionAssetEvidence> {
        let mut merged = relation.clone();
        if !install.current()
            || !merged.collect(install.assets.iter().map(|(p, i)| (p.clone(), *i)))
        {
            return None;
        }
        if let Some(stitch) = stitch
            && (!stitch.assets_current()
                || !merged.collect(stitch.assets.assets.iter().map(|(p, i)| (p.clone(), *i))))
        {
            return None;
        }
        let mut leg = first;
        for _ in 0..4 {
            if !leg.captured_assets_current()
                || !merged.collect(leg.assets.assets.iter().map(|(p, i)| (p.clone(), *i)))
            {
                return None;
            }
            if let Some(next) = leg.prepared.as_deref() {
                leg = next;
            } else {
                return merged.current().then_some(merged);
            }
        }
        None
    }
    pub fn stage_local_arrival(
        &self,
        request: GroundStaticJoinRequest,
        points: Vec<Vec3>,
        surfaces: Vec<Option<RouteSurface>>,
        mut token: VisionAssetEvidence,
        stop: &(dyn Fn() -> bool + Sync),
        allowed: impl Fn(WorldPosition, Vec3) -> bool,
    ) -> Option<CheckedGroundHorizon> {
        if stop()
            || points.first() != Some(&request.current.point)
            || points.len() != surfaces.len()
            || points.last()?.distance(request.destination) > request.acceptable_range
            || !token.current()
            || points
                .windows(2)
                .any(|pair| pair[0].distance(pair[1]) > request.maximum_step + 0.0001)
        {
            return None;
        }
        let target = *points.last()?;
        let mut raw =
            planned_route(request.current.map, request.destination, points, surfaces).ok()?;
        raw.connector_prefix_len = raw.points.len();
        raw.replan_at_end = false;
        let mut diagnostic = GroundHorizonDiagnostic::default();
        let proof =
            self.checked_ground_horizon_observed(&raw, request, stop, allowed, &mut diagnostic)?;
        if proof.endpoint.point != target
            || GroundCandidateObservation::from_checked(request, Some(&proof), None, false)
                .continuation
                != GroundObservedContinuation::Arrived
            || !token.collect(proof.assets.assets.iter().map(|(p, id)| (p.clone(), *id)))
            || !token.current()
            || stop()
        {
            return None;
        }
        Some(proof)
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

    /// Exact latest checked step, including the legacy separating escape.
    pub fn positively_checked_ground_step(&self, current: WorldPosition, next: Vec3) -> bool {
        self.exact_checked_ground_step(current, next, true)
    }

    /// The same, latest exact endpoint support sample, if still available at
    /// an observed pose. Diagnostic only; no new query or floor inference.
    pub fn observed_step_support_surface(&self, observed: WorldPosition) -> Option<RouteSurface> {
        let revision = self.installed_route_revision();
        let guard = lock_recover(&self.geometry);
        let evidence = guard.as_ref()?;
        if evidence.map != observed.map
            || evidence.route_revision != revision
            || !evidence.assets_current()
            || evidence.assessment != Some(LocalRouteAssessment::Clear)
            || evidence.static_clearance != Some(StaticClearance::Clear)
            || evidence.probes.as_ref()?.last()
                != Some(&[observed.point.x, observed.point.y, observed.point.z])
        {
            return None;
        }
        evidence
            .sample
            .as_ref()?
            .exact_surfaces
            .last()
            .copied()
            .flatten()
    }

    /// A separating escape is not clearance for an ordinary checked horizon.
    pub fn strictly_clear_ground_step(&self, current: WorldPosition, next: Vec3) -> bool {
        self.exact_checked_ground_step(current, next, false)
    }

    fn exact_checked_ground_step(
        &self,
        current: WorldPosition,
        next: Vec3,
        allow_separating: bool,
    ) -> bool {
        let revision = self.installed_route_revision();
        lock_recover(&self.geometry)
            .as_ref()
            .is_some_and(|evidence| {
                evidence.map == current.map
                    && evidence.route_revision == revision
                    && evidence.assets_current()
                    && evidence.assessment == Some(LocalRouteAssessment::Clear)
                    && (evidence.static_clearance == Some(StaticClearance::Clear)
                        || (allow_separating
                            && evidence.static_clearance == Some(StaticClearance::Separating)))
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
        within_route_planning_budget(cancelled, |route_cancelled| {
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
            let (route_points, corridor) = navigation.route_cancellable_with_corridor(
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
            let mut planned = planned_route(current.map, destination, points, surfaces)?;
            planned.corridor = corridor.map(|leg| Arc::from(vec![leg]));
            Ok(planned)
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
                within_route_planning_budget(cancelled, |route_cancelled| {
                    self.plan_route_via_until(current, waypoint, destination, route_cancelled)
                })
            }
        }
    }

    /// Plan legs through caller-selected waypoints. The joined route keeps the
    /// original destination and carries ground surfaces throughout.
    pub fn plan_ground_route_via(
        &self,
        current: WorldPosition,
        waypoint: Vec3,
        destination: Vec3,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<PlannedRoute, NavigationError> {
        self.plan_ground_route_through(current, &[waypoint], destination, cancelled)
    }

    fn plan_ground_route_through(
        &self,
        current: WorldPosition,
        waypoints: &[Vec3],
        destination: Vec3,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<PlannedRoute, NavigationError> {
        within_route_planning_budget(cancelled, |route_cancelled| {
            let mut projected = Vec::with_capacity(waypoints.len());
            for &waypoint in waypoints {
                projected.push(
                    self.project_grounded_waypoint_until(
                        WorldPosition {
                            point: waypoint,
                            ..current
                        },
                        route_cancelled,
                    )?
                    .point,
                );
            }
            self.plan_route_through_until(current, &projected, destination, route_cancelled, false)
        })
    }

    fn plan_route_via_until(
        &self,
        current: WorldPosition,
        waypoint: Vec3,
        destination: Vec3,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<PlannedRoute, NavigationError> {
        self.plan_route_through_until(current, &[waypoint], destination, cancelled, false)
    }

    fn plan_route_through_until(
        &self,
        current: WorldPosition,
        waypoints: &[Vec3],
        destination: Vec3,
        cancelled: &(dyn Fn() -> bool + Sync),
        verified_entrance_detour: bool,
    ) -> Result<PlannedRoute, NavigationError> {
        let nav = self
            .navigation
            .as_ref()
            .ok_or(NavigationError::MissingNavigationData)?;
        let as_xyz = |v: Vec3| (v.x, v.y, v.z);
        let mut points: Vec<[f32; 3]> = Vec::new();
        let mut corridor = Some(Vec::<crate::detour::DirectedCorridor>::new());
        let mut independent = Some(Vec::<crate::detour::DirectedCorridor>::new());
        let mut leg_start = as_xyz(current.point);
        for (index, target) in waypoints
            .iter()
            .copied()
            .chain(std::iter::once(destination))
            .enumerate()
        {
            let (leg, observed) = nav
                .route_cancellable_with_corridor(
                    current.map,
                    leg_start,
                    as_xyz(target),
                    false,
                    cancelled,
                )
                .map_err(|err| {
                    use crate::detour::{NavigationEndpoint, NavigationError as Cause};
                    let mut error = NavigationError::from(err);
                    if let NavigationError::Detour(Cause::NoNearbyPolygon { endpoint, .. }) =
                        &mut error
                        && ((*endpoint == NavigationEndpoint::Destination
                            && index < waypoints.len())
                            || (*endpoint == NavigationEndpoint::Start && index > 0))
                    {
                        *endpoint = NavigationEndpoint::IntermediateWaypoint;
                    }
                    error
                })?;
            if let Some(legs) = independent.as_mut() {
                if let Some(next) = observed.as_ref() {
                    legs.push(next.clone());
                } else {
                    independent = None;
                }
            }
            if let Some(previous) = corridor.as_mut() {
                match observed {
                    Some(next)
                        if previous.last().is_none_or(|last| {
                            last.projected_goal == next.projected_origin && last.goal == next.start
                        }) =>
                    {
                        previous.push(next)
                    }
                    _ => corridor = None,
                }
            }
            let first = *leg.first().ok_or(NavigationError::EmptyRoute)?;
            if let Some(&prev_end) = points.last()
                && route_length(&[prev_end, first]) > 0.25
            {
                return Err(NavigationError::RouteCursorMissing);
            }
            let skip = usize::from(!points.is_empty());
            points.extend(leg.into_iter().skip(skip));
            leg_start = points
                .last()
                .copied()
                .map(|[x, y, z]| (x, y, z))
                .ok_or(NavigationError::EmptyRoute)?;
        }
        let length = route_length(&points);
        let distance = (destination.x - current.point.x).hypot(destination.y - current.point.y);
        if !length.is_finite() || (!verified_entrance_detour && length > distance * 2.0 + 40.0) {
            return Err(NavigationError::RetryExhausted);
        }
        let surfaces = nav.route_surfaces_cancellable(current.map, &points, cancelled)?;
        let points = points
            .into_iter()
            .map(|[x, y, z]| Vec3::new(x, y, z))
            .collect();
        let mut planned = planned_route(current.map, destination, points, surfaces)?;
        if corridor.is_none() {
            planned.independent_legs = independent.map(Arc::from);
        }
        planned.corridor = corridor.map(Arc::from);
        Ok(planned)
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
        let policy = if plan.replan_at_end && plan.exact_connector_terminal {
            ConnectorEndPolicy::CheckedTerminal
        } else {
            ConnectorEndPolicy::LegacyRange
        };
        self.install_route_with_end_policy(plan, current, policy, None);
    }

    /// Ordinary checked-horizon admission selects exact intermediate and
    /// terminal contact. A generated partial connector selects terminal only.
    pub fn install_checked_horizon_route(&self, plan: PlannedRoute, current: Vec3) {
        self.install_route_with_end_policy(
            plan,
            current,
            ConnectorEndPolicy::CheckedEndpoint,
            None,
        );
    }

    /// Install the same checked route, retaining only its exact proof token
    /// for optional future cursor stitches. Legacy installs never acquire it.
    pub fn install_checked_horizon_route_with_proof(
        &self,
        plan: PlannedRoute,
        current: Vec3,
        proof: Option<CheckedHorizonInstallProof>,
    ) {
        let proof = proof.filter(|proof| {
            proof.request.current.point == current
                && proof.request.current.map == plan.map
                && proof.request.destination == plan.destination
                && plan.rejection_identity()["identity"].as_u64() == Some(proof.segment_identity)
        });
        self.install_route_with_end_policy(
            plan,
            current,
            ConnectorEndPolicy::CheckedEndpoint,
            proof,
        );
    }

    fn install_route_with_end_policy(
        &self,
        plan: PlannedRoute,
        current: Vec3,
        policy: ConnectorEndPolicy,
        checked_install_proof: Option<CheckedHorizonInstallProof>,
    ) {
        *lock_recover(&self.geometry) = None;
        let revision = self
            .route_revision
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        let mut route = RouteCursor::new(plan, current, revision);
        route.connector_end_policy = policy;
        route.checked_install_proof = checked_install_proof;
        *lock_recover(&self.route) = Some(route);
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
                    self.resolve_ground_z(
                        WorldPosition {
                            point: probe,
                            ..current
                        },
                        GroundZMode::TerrainOnly,
                        &|| false,
                    )
                    .map(|resolved| resolved.point.z)
                })?;
            return Ok(Some(step));
        };
        // The route cursor already advances past reached intermediate points.
        let (waypoint, route_index, final_waypoint, terminal_checked_route) =
            self.ground_route_waypoint(navigation, current, destination)?;
        if terminal_checked_route {
            // A terminal positive horizon reaches the semantic arrival
            // envelope, not necessarily the raw destination point. Test
            // the original goal first; a second range around its proved
            // endpoint would stop outside the intended interaction sphere.
            if !acceptable_range.is_finite() || acceptable_range < 0. {
                return Err(NavigationError::InvalidCoordinate);
            }
            let distance = if use_3d_arrival {
                current.point.distance(destination)
            } else {
                (current.point.x - destination.x).hypot(current.point.y - destination.y)
            };
            if distance <= acceptable_range {
                return Ok(None);
            }
            if final_waypoint && current.point == waypoint {
                return Err(NavigationError::RouteCursorMissing);
            }
        }
        let target = RouteStepTarget {
            waypoint,
            index: route_index,
            final_waypoint: final_waypoint && !terminal_checked_route,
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
        let old_distance = (waypoint.x - current.point.x).hypot(waypoint.y - current.point.y);
        // Keep the usual first retry. A slightly longer stride can land
        // on a verified incline when a shorter one stops below its lip.
        for fraction in [0.6, 0.7, 0.4, 0.25] {
            let maximum = self.maximum_step * fraction;
            if maximum < 0.10 {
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
        match self.validate_local_geometry(navigation, current, step) {
            Err(NavigationError::FloorDiscontinuity) => {
                let corner = lock_recover(&self.geometry)
                    .as_ref()
                    .and_then(|e| e.sample.as_ref()?.unsupported_corner);
                let Some(corner) = corner else {
                    return Err(NavigationError::FloorDiscontinuity);
                };
                if corner.distance(current.point) >= step.next.distance(current.point)
                    || corner.distance(target.waypoint) >= current.point.distance(target.waypoint)
                {
                    return Err(NavigationError::FloorDiscontinuity);
                }
                step.next = corner;
                self.apply_routed_ground_height(
                    navigation,
                    current,
                    target.waypoint,
                    target.index,
                    &mut step,
                )?;
                if step.next.x != corner.x || step.next.y != corner.y || step.next == current.point
                {
                    return Err(NavigationError::FloorDiscontinuity);
                }
                self.validate_local_geometry(navigation, current, step)?;
                if !self.strictly_clear_ground_step(current, step.next) {
                    return Err(NavigationError::FloorDiscontinuity);
                }
            }
            other => other?,
        }
        Ok(Some(step))
    }

    fn validate_local_geometry(
        &self,
        navigation: &NavigationData,
        current: WorldPosition,
        step: MovementStep,
    ) -> Result<(), NavigationError> {
        self.validate_local_geometry_capture(navigation, current, step, None)
    }

    fn validate_local_geometry_capture(
        &self,
        navigation: &NavigationData,
        current: WorldPosition,
        step: MovementStep,
        assets: Option<&mut VisionAssetEvidence>,
    ) -> Result<(), NavigationError> {
        let route_revision = self.installed_route_revision();
        *lock_recover(&self.geometry) = None;
        let mut exact_assets = VisionAssetEvidence {
            origin_surface: None,
            assets: Default::default(),
        };
        let probes = local_segment_points(current.point, step.next);
        let sample = probes.as_ref().and_then(|probes| {
            let (mut sample, used) =
                navigation.local_geometry_sample_with_assets(current.map, probes)?;
            sample.unsupported_corner = navigation.unsupported_corner(
                current.map,
                &[*probes.first()?, *probes.last()?],
                &[
                    *sample.exact_surfaces.first()?,
                    *sample.exact_surfaces.last()?,
                ],
            );
            exact_assets.collect(used).then_some(sample)
        });
        let mut assessment = sample
            .as_ref()
            .map(|s| s.assess(Instant::now(), LOCAL_VISION_MAX_DROP_YARDS));
        let mut static_clearance = None;
        let mut static_blocker = None;
        if assessment == Some(LocalRouteAssessment::Clear) {
            static_clearance = Some(StaticClearance::Unknown);
            if let (Some(probes), Some(sample)) = (probes.as_ref(), sample.as_ref())
                && let Some(agent) = navigation.ground_agent(current.map, probes)
            {
                // Floor continuity is not enough: reject a steep climb even
                // when adjacent sampled heights are within the old delta cap.
                // Check grade across consecutive supported samples, skipping
                // only an already-approved single interior polygon seam.
                let mut previous_supported = None::<Vec3>;
                let mut grade_ok = agent.supports_grade(current.point, step.next);
                for (index, (probe, height)) in probes.iter().zip(sample.points.iter()).enumerate()
                {
                    if !grade_ok {
                        break;
                    }
                    let Some(z) = height.height else {
                        if !sample.is_bridged_polygon_seam(index) {
                            grade_ok = false;
                        }
                        continue;
                    };
                    let point = Vec3::new(probe[0], probe[1], z);
                    if let Some(prev) = previous_supported
                        && !agent.supports_grade(prev, point)
                    {
                        grade_ok = false;
                        break;
                    }
                    previous_supported = Some(point);
                }
                if grade_ok {
                    let mut floors = if self.capture_exact_assets || assets.is_none() {
                        lock_recover(&self.floors)
                    } else {
                        self.floors
                            .try_lock()
                            .map_err(|_| NavigationError::LocalGeometryUnavailable)?
                    };
                    let ((clearance, blocker), used) = floors.with_asset_evidence(|floors| {
                        floors.clearance_evidence(
                            &self.vmaps_dir,
                            current.map,
                            current.point,
                            step.next,
                            agent,
                        )
                    });
                    if !exact_assets.collect(used) {
                        return Err(NavigationError::LocalGeometryUnavailable);
                    }
                    static_clearance = Some(clearance);
                    static_blocker = blocker;
                    if sample.assess(Instant::now(), LOCAL_VISION_MAX_DROP_YARDS)
                        == LocalRouteAssessment::Stale
                    {
                        assessment = Some(LocalRouteAssessment::Stale);
                    }
                } else {
                    assessment = Some(LocalRouteAssessment::UnsafeDrop);
                }
            }
        }
        // A changed asset or installed route is contradictory evidence, not
        // a successful step. A missing token cannot support positive clearance.
        if assessment.is_some()
            && (!exact_assets.current() || self.installed_route_revision() != route_revision)
        {
            assessment = Some(LocalRouteAssessment::Stale);
        }
        if let Some(token) = assets
            && !token.collect(
                exact_assets
                    .assets
                    .iter()
                    .map(|(path, id)| (path.clone(), *id)),
            )
        {
            assessment = Some(LocalRouteAssessment::Stale);
        }
        let exact_assets = exact_assets.current().then_some(exact_assets);
        *lock_recover(&self.geometry) = Some(GeometryEvidence {
            recorded_at: Instant::now(),
            route_revision,
            map: current.map,
            probes,
            sample,
            assessment,
            static_clearance,
            static_blocker,
            shortened_for_static_obstruction: false,
            ground_contact_failure: None,
            exact_assets,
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
                let resolved = self.resolve_ground_z(
                    WorldPosition { point, ..current },
                    GroundZMode::RoutedContact {
                        current,
                        navigation: Some(navigation),
                        route_reference: Some((waypoint, surfaces)),
                    },
                    &|| false,
                )?;
                last = Some(resolved);
                Ok(resolved.point.z)
            });
        if let Some(resolved) = last {
            if matches!(&result, Err(NavigationError::FloorDiscontinuity)) {
                self.record_ground_contact_discontinuity(
                    current,
                    Vec3 {
                        z: resolved.reference_z,
                        ..resolved.point
                    },
                    resolved.point.z,
                );
            }
            tracing::trace!(evidence = ?resolved.evidence, route_z = resolved.reference_z, ground_z = resolved.point.z, "resolved routed ground contact");
            step.ground_heights = Some((resolved.reference_z, resolved.point.z));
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
            route_revision: self.installed_route_revision(),
            map: current.map,
            probes: None,
            sample: None,
            assessment: None,
            static_clearance: None,
            static_blocker: None,
            shortened_for_static_obstruction: false,
            exact_assets: None,
            ground_contact_failure: Some(GroundContactFailure {
                observed_z: current.point.z,
                destination: requested,
                sampled_floor_z,
                vertical_delta_yards: sampled_floor_z - current.point.z,
                maximum_vertical_delta_yards: MAX_GROUND_VERTICAL_STEP,
            }),
        });
    }

    fn resolve_contact_ground_z(
        &self,
        current: WorldPosition,
        probe: Vec3,
        navigation: Option<&NavigationData>,
    ) -> (f32, GroundZEvidence) {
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
        self.select_ground_contact(
            current,
            probe,
            agent,
            floor,
            self.terrain
                .ground_height(current.map, probe.x, probe.y)
                .ok(),
            || {
                self.terrain
                    .ground_height(current.map, current.point.x, current.point.y)
                    .ok()
            },
        )
    }

    /// Shared selection; executing a route can retain its checked mesh reference.
    /// An advisory observer must instead require a witnessed physical contact.
    fn select_ground_contact(
        &self,
        current: WorldPosition,
        probe: Vec3,
        agent: Option<crate::vmap::GroundAgent>,
        floor: Option<f32>,
        terrain: Option<f32>,
        previous_terrain: impl FnOnce() -> Option<f32>,
    ) -> (f32, GroundZEvidence) {
        if let Some(floor) = floor {
            // When VMAP, terrain, and MMAP all exist near the player, pick the
            // surface closest to the player's current elevation within
            // FLOOR_MATCH_YARDS so underground VMAP facets cannot drop a player
            // through solid ground. Caves/tunnels (terrain far above) and
            // bridges (floor closer than terrain) preserve the VMAP floor.
            if let Some(terrain) = terrain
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
                return (terrain, GroundZEvidence::TerrainRefinement);
            }
            return (floor, GroundZEvidence::VmapSupport);
        }
        let Some(terrain) = terrain else {
            return (probe.z, GroundZEvidence::RouteReference);
        };
        // Stay on continuous terrain across polygon boundaries. A single
        // elevated raster sample must not move the player to a different floor.
        let refined = if (terrain - probe.z).abs() <= crate::vmap::FLOOR_MATCH_YARDS
            && (terrain - current.point.z).abs() <= self.maximum_step
            && previous_terrain().is_some_and(|z| (z - current.point.z).abs() < 0.1)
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
            return (probe.z, GroundZEvidence::RouteReference);
        }
        let evidence = if refined == probe.z && (terrain - probe.z).abs() > 0.5 {
            GroundZEvidence::RouteReference
        } else {
            GroundZEvidence::TerrainRefinement
        };
        (refined, evidence)
    }

    fn ground_route_waypoint(
        &self,
        navigation: &NavigationData,
        current: WorldPosition,
        destination: Vec3,
    ) -> Result<(Vec3, usize, bool, bool), NavigationError> {
        // A checked partial connector ends without authorizing a new raw
        // route or reporting arrival. The owner must replan to its goal.
        if self.local_connector_end_reached(current, destination)
            || lock_recover(&self.route)
                .as_ref()
                .is_some_and(|route| route.checked_endpoint_contact_mismatch(current, destination))
        {
            return Err(NavigationError::RouteCursorMissing);
        }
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
                replan_at_end: false,
                connector_prefix_len: 0,
                connector_end_policy: ConnectorEndPolicy::LegacyRange,
                checked_install_proof: None,
                index,
            });
        }
        self.advance_route_cursor(current.point);
        let guard = lock_recover(&self.route);
        let route = guard.as_ref().ok_or(NavigationError::RouteCursorMissing)?;
        if route
            .near_exact_intermediate_contact(current.point)
            .is_some_and(|contact| !route.intermediate_forward_gap(current.point, contact))
        {
            return Err(NavigationError::RouteCursorMissing);
        }
        Ok((
            route
                .points
                .get(route.index)
                .copied()
                .unwrap_or(route.destination),
            route.index,
            route.index + 1 >= route.points.len() && !route.replan_at_end,
            !route.replan_at_end
                && route.connector_prefix_len == route.points.len()
                && route
                    .points
                    .last()
                    .is_some_and(|end| *end != route.destination),
        ))
    }

    fn advance_route_cursor(&self, current: Vec3) {
        let mut guard = lock_recover(&self.route);
        let Some(route) = guard.as_mut() else {
            return;
        };
        route.last_position = current;
        route.advance_checked_contact_index(current);
        while route.index + 1 < route.points.len() {
            if route.index < route.connector_prefix_len {
                break;
            }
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
                    self.resolve_ground_z(
                        WorldPosition { point, ..player },
                        GroundZMode::RoutedContact {
                            current: player,
                            navigation: self.navigation.as_deref(),
                            route_reference: None,
                        },
                        &|| false,
                    )
                    .is_ok_and(|resolved| {
                        current.distance(resolved.point) <= INTERMEDIATE_WAYPOINT_RANGE
                    })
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
    plan: impl FnOnce(&(dyn Fn() -> bool + Sync)) -> Result<T, NavigationError>,
) -> Result<T, NavigationError> {
    let work = PlanningWork::default();
    let interruption = || {
        if cancelled() {
            Some(NavigationError::RoutePlanningCancelled)
        } else if !work.take_checkpoint() {
            Some(NavigationError::RetryExhausted)
        } else {
            None
        }
    };
    if let Some(cause) = interruption() {
        return Err(cause);
    }
    let result = plan(&|| interruption().is_some());
    // Recheck after the last operation too: a completed search must not
    // return a stale plan after cancellation or deterministic work exhaustion.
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

fn portal_side(portal: [Vec3; 2], point: Vec3) -> f64 {
    let [p, q] = portal;
    let x = |v: Vec3| f64::from(v.x);
    let y = |v: Vec3| f64::from(v.y);
    (x(q) - x(p)) * (y(point) - y(p)) - (y(q) - y(p)) * (x(point) - x(p))
}

pub fn crosses_exact_ground_portal(path: &[WorldPosition], portal: [Vec3; 2]) -> bool {
    let [p, q] = portal;
    let Some(first) = path.first() else {
        return false;
    };
    if !p.is_finite()
        || !q.is_finite()
        || path
            .iter()
            .any(|pose| pose.map != first.map || !pose.point.is_finite())
    {
        return false;
    }
    let delta = |a: Vec3, b: Vec3| {
        [
            f64::from(b.x) - f64::from(a.x),
            f64::from(b.y) - f64::from(a.y),
            f64::from(b.z) - f64::from(a.z),
        ]
    };
    let edge = delta(p, q);
    let edge_length_squared = edge[0] * edge[0] + edge[1] * edge[1];
    if edge_length_squared == 0. {
        return false;
    }
    let contact_matches = |point: Vec3| {
        let offset = delta(p, point);
        let u = (offset[0] * edge[0] + offset[1] * edge[1]) / edge_length_squared;
        (-0.001..=1.001).contains(&u)
            && (offset[2] - edge[2] * u).abs() <= f64::from(crate::vmap::FLOOR_MATCH_YARDS)
    };
    let segment_crosses = |a: Vec3, b: Vec3| {
        let cross = |a: [f64; 3], b: [f64; 3]| a[0] * b[1] - a[1] * b[0];
        let motion = delta(a, b);
        let offset = delta(a, p);
        let determinant = cross(motion, edge);
        if determinant.abs() < 0.0001 {
            return false;
        }
        let t = cross(offset, edge) / determinant;
        let u = cross(offset, motion) / determinant;
        (0. ..=1.).contains(&t)
            && (-0.001..=1.001).contains(&u)
            && (motion[2] * t - offset[2] - edge[2] * u).abs()
                <= f64::from(crate::vmap::FLOOR_MATCH_YARDS)
    };
    // A sampled path may land exactly on a portal before continuing. A
    // boundary sample alone is not a crossing: require strictly opposite
    // sides and keep every intervening contact on this finite portal/floor.
    let mut prior: Option<(Vec3, f64)> = None;
    let mut boundary_contact = false;
    let mut boundary_valid = true;
    for pose in path {
        let point = pose.point;
        let side = portal_side(portal, point);
        if side == 0. {
            boundary_contact = true;
            boundary_valid &= contact_matches(point);
            continue;
        }
        if let Some((old, old_side)) = prior
            && old_side * side < 0.
            && (if boundary_contact {
                boundary_valid
            } else {
                segment_crosses(old, point)
            })
        {
            return true;
        }
        prior = Some((point, side));
        boundary_contact = false;
        boundary_valid = true;
    }
    false
}

#[cfg(test)]
mod tests {
    #[test]
    #[ignore = "requires deployed captured Coldridge support and VMAP assets"]
    fn diagnostic_coldridge_body_before_support_gap() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let points: [[f32; 3]; 5] =
            serde_json::from_str(include_str!("../tests/fixtures/coldridge-support.json")).unwrap();
        let c = MovementController::new_with_mmaps_and_vmaps(
            crate::terrain::TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap()
        .with_maximum_step(0.7);
        let nav = c.navigation.as_ref().unwrap();
        let from = WorldPosition {
            map: 0,
            point: Vec3::new(points[0][0], points[0][1], points[0][2]),
            orientation: 0.,
        };
        let step = |i: usize| MovementStep {
            next: Vec3::new(points[i][0], points[i][1], points[i][2]),
            ground_heights: None,
            remaining: 0.,
            remaining_basis: RouteDistanceBasis::ThreeD,
            remaining_target: Vec3::new(points[i][0], points[i][1], points[i][2]),
        };
        let mut probe = c.isolated_probe(0.7);
        probe.capture_exact_assets = true;
        assert_eq!(
            local_segment_points(from.point, step(4).next).unwrap(),
            points
        );
        assert_eq!(
            probe.validate_local_geometry(nav, from, step(4)),
            Err(NavigationError::LocalGeometryBlocked)
        );
        assert_eq!(
            probe.local_geometry_failure(from),
            Some(LocalGeometryFailureKind::GroundSupport)
        );
        assert!(probe.current_static_obstruction_segment(from).is_none());
        eprintln!("BODY BASE FULL {}", probe.geometry_snapshot().unwrap());
        let request = GroundStaticJoinRequest {
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
            current: from,
            destination: Vec3::new(-5590.81, -523.344, 399.735),
            maximum_step: 0.7,
            acceptable_range: 3.75,
            use_3d_arrival: true,
        };
        let full_before = probe.geometry_snapshot().unwrap();
        let retained = probe
            .capture_supported_prefix_blocker(request, from, &|| false)
            .expect("independent exact supported prefix blocker");
        assert_eq!(retained.from(), from);
        assert_eq!(retained.attempted_to(), step(4).next);
        assert_eq!(retained.prefix_to(), step(2).next);
        let full_after = probe.geometry_snapshot().unwrap();
        for key in [
            "assessment",
            "probes",
            "samples",
            "static_clearance",
            "static_blocker",
        ] {
            assert_eq!(full_before[key], full_after[key]);
        }
        assert_eq!(
            probe.local_geometry_failure(from),
            Some(LocalGeometryFailureKind::GroundSupport)
        );
        assert!(probe.current_static_obstruction_segment(from).is_none());
        assert!(c.revalidate_supported_prefix_blocker(request, from, &retained, &|| false));
        assert!(!c.revalidate_supported_prefix_blocker(request, from, &retained, &|| true));
        let changed_goal = GroundStaticJoinRequest {
            destination: Vec3::default(),
            ..request
        };
        assert!(!c.revalidate_supported_prefix_blocker(changed_goal, from, &retained, &|| false));
        let changed_range = GroundStaticJoinRequest {
            acceptable_range: 5.,
            ..request
        };
        assert!(!c.revalidate_supported_prefix_blocker(changed_range, from, &retained, &|| false));
        let changed_owner = GroundStaticJoinRequest {
            context: GroundPreviewContext {
                character: 2,
                ..request.context
            },
            ..request
        };
        assert!(!c.revalidate_supported_prefix_blocker(changed_owner, from, &retained, &|| false));
        let changed_terminal = WorldPosition {
            point: step(1).next,
            ..from
        };
        assert!(!c.revalidate_supported_prefix_blocker(
            request,
            changed_terminal,
            &retained,
            &|| false
        ));
        let mut stale_assets = retained.clone();
        stale_assets.assets.assets.clear();
        assert!(!c.revalidate_supported_prefix_blocker(request, from, &stale_assets, &|| false));
        let mut changed_chord = retained.clone();
        changed_chord.attempted_to = step(3).next;
        assert!(!c.revalidate_supported_prefix_blocker(request, from, &changed_chord, &|| false));
        let mut changed_tail = retained.clone();
        changed_tail.full_tiles[4][0] += 1;
        assert!(!c.revalidate_supported_prefix_blocker(request, from, &changed_tail, &|| false));
        let mut changed_tail_probe = retained.clone();
        changed_tail_probe.full_probes[4][1] += 0.001;
        assert!(!c.revalidate_supported_prefix_blocker(
            request,
            from,
            &changed_tail_probe,
            &|| false
        ));
        let full_token = lock_recover(&probe.geometry)
            .as_ref()
            .unwrap()
            .exact_assets
            .clone()
            .expect("original full sampled MMAP token");
        assert!(
            full_token
                .assets
                .iter()
                .all(|(path, id)| retained.assets.assets.get(path) == Some(id))
        );

        // Synthetic separate-tail asset identity control only. The deployed
        // captured chord is within one tile, so do not change deployed assets
        // or claim a synthetic cross-tile movement proof.
        let tail_file =
            std::env::temp_dir().join(format!("wow-supported-prefix-tail-{}", std::process::id()));
        std::fs::write(&tail_file, b"tail asset identity").unwrap();
        let mut separate_tail = retained.clone();
        assert!(separate_tail.assets.collect([(
            tail_file.clone(),
            crate::terrain::asset_identity(&tail_file).unwrap()
        )]));
        assert!(separate_tail.matches(request, from));
        std::fs::write(&tail_file, b"changed separate tail asset identity").unwrap();
        assert!(!separate_tail.matches(request, from));
        assert!(!c.revalidate_supported_prefix_blocker(request, from, &separate_tail, &|| false));
        std::fs::remove_file(tail_file).unwrap();
        eprintln!("BODY RETAINED EXACT {}", retained.summary());
        lock_recover(&probe.geometry).as_mut().unwrap().recorded_at =
            Instant::now() - Duration::from_secs(1);
        assert!(
            probe
                .capture_supported_prefix_blocker(request, from, &|| false)
                .is_some()
        );
        lock_recover(&probe.geometry).as_mut().unwrap().exact_assets = None;
        assert!(
            probe
                .capture_supported_prefix_blocker(request, from, &|| false)
                .is_none()
        );

        let (sample, used) = nav.local_geometry_sample_with_assets(0, &points).unwrap();
        let named = sample.exact_surfaces[0].unwrap();
        assert!(
            sample.exact_surfaces[..3]
                .iter()
                .all(|s| s.is_some_and(|s| s.same_ground_identity(named)))
        );
        assert!(sample.exact_surfaces[3..].iter().all(Option::is_none));
        assert!(
            nav.exact_ground_support_current(
                0,
                &points[..3],
                &sample.exact_surfaces[..3]
                    .iter()
                    .copied()
                    .flatten()
                    .collect::<Vec<_>>(),
                &|| false
            )
        );
        let agent = nav.ground_agent(0, &points[..3]).unwrap();
        let mut token = VisionAssetEvidence::from_exact_assets(used).unwrap();
        let ((floor_heights, body), used) = lock_recover(&c.floors).with_asset_evidence(|f| {
            let heights = points[..3]
                .iter()
                .map(|p| {
                    f.verified_support_height(&c.vmaps_dir, 0, Vec3::new(p[0], p[1], p[2]), agent)
                })
                .collect::<Vec<_>>();
            let body = f.clearance_evidence(&c.vmaps_dir, 0, from.point, step(2).next, agent);
            (heights, body)
        });
        assert!(token.collect(used) && token.current());
        assert!(
            floor_heights
                .iter()
                .zip(points)
                .all(|(h, p)| h.is_some_and(|z| (z - p[2]).abs() < crate::vmap::FLOOR_MATCH_YARDS))
        );
        assert_eq!(body.0, StaticClearance::Blocked);
        assert_eq!(body.1.as_deref(), Some("Anvilmarpass.wmo.vmo"));
        eprintln!(
            "BODY SUPPORTED PREFIX own={named:?} floor={floor_heights:?} sweep={body:?} current_assets={}",
            token.current()
        );
        assert_eq!(
            probe.validate_local_geometry(nav, from, step(2)),
            Err(NavigationError::LocalGeometryBlocked)
        );
        eprintln!(
            "BODY PREFIX ACTUAL NORMAL CHECK {}",
            probe.geometry_snapshot().unwrap()
        );
        assert_eq!(
            probe.local_geometry_failure(from),
            Some(LocalGeometryFailureKind::StaticObstruction)
        );
        assert_eq!(
            probe.current_static_obstruction_segment(from),
            Some((from, step(2).next))
        );
        // A full ordinary static-blocked chord is still not this special
        // incomplete-support witness, even on the exact same polygon.
        assert!(
            probe
                .capture_supported_prefix_blocker(request, from, &|| false)
                .is_none()
        );
        // Same named polygon, distinct actual direction away from wall:
        // the local prefix token cannot reject this independently clear step.
        let other = Vec3::new(
            2. * from.point.x - step(2).next.x,
            2. * from.point.y - step(2).next.y,
            2. * from.point.z - step(2).next.z,
        );
        let result = probe.validate_local_geometry(
            nav,
            from,
            MovementStep {
                next: other,
                remaining: 0.,
                ground_heights: None,
                remaining_basis: RouteDistanceBasis::ThreeD,
                remaining_target: other,
            },
        );
        let other_geometry = probe.geometry_snapshot().unwrap();
        eprintln!("BODY SAME POLYGON DISTINCT {other_geometry}");
        assert!(result.is_ok());
        assert!(probe.strictly_clear_ground_step(from, other));
        assert!(
            other_geometry["samples"]
                .as_array()
                .unwrap()
                .iter()
                .all(|p| p["polygon"] == 2533)
        );
        assert!(
            probe
                .capture_supported_prefix_blocker(request, from, &|| false)
                .is_none()
        );
    }

    #[test]
    fn separation_episode_blocker_is_exact_captured_advisory() {
        let file =
            std::env::temp_dir().join(format!("wow-separation-episode-{}", std::process::id()));
        std::fs::write(&file, b"exact asset").unwrap();
        let assets = VisionAssetEvidence::from_exact_assets([(
            file.clone(),
            crate::terrain::asset_identity(&file).unwrap(),
        )])
        .unwrap();
        let request = GroundStaticJoinRequest {
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
            current: WorldPosition {
                map: 0,
                point: Vec3::new(0., 0., 0.),
                orientation: 0.,
            },
            destination: Vec3::new(5., 0., 0.),
            maximum_step: 0.7,
            acceptable_range: 0.6,
            use_3d_arrival: true,
        };
        let step = MovementStep {
            next: Vec3::new(0.7, 0., 0.),
            ground_heights: None,
            remaining: 5.,
            remaining_basis: RouteDistanceBasis::ThreeD,
            remaining_target: request.destination,
        };
        let mut diagnostic = GroundHorizonDiagnostic {
            separation: Some(GroundSeparationWitness { request, step }),
            observed_negative: Some(Box::new(GroundKnownNegative {
                request,
                key: GroundKnownNegativeKey {
                    kind: GroundKnownNegativeKind::SeparationOnly,
                    from: request.current,
                    to: step.next,
                },
                assets,
                hole_support: None,
            })),
            ..Default::default()
        };
        let token = diagnostic.separation_episode_blocker().unwrap();
        assert!(token.current(
            request.context,
            request.current,
            request.destination,
            request.acceptable_range
        ));
        assert!(!token.current(request.context, request.current, request.destination, 1.));
        diagnostic.checked_steps = 1;
        assert!(diagnostic.separation_episode_blocker().is_none());
        diagnostic.checked_steps = 0;
        diagnostic.observed_negative.as_mut().unwrap().key.kind =
            GroundKnownNegativeKind::StaticBlocked;
        assert!(diagnostic.separation_episode_blocker().is_none());
        std::fs::remove_file(file).unwrap();
        assert!(!token.current(
            request.context,
            request.current,
            request.destination,
            request.acceptable_range
        ));
    }

    #[test]
    fn candidate_observation_only_counts_exact_contiguous_checked_strips() {
        let request = GroundStaticJoinRequest {
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
            current: WorldPosition {
                map: 0,
                point: Vec3::new(1., 2., 3.),
                orientation: 0.,
            },
            destination: Vec3::new(5., 2., 3.),
            maximum_step: 0.7,
            acceptable_range: 0.6,
            use_3d_arrival: true,
        };
        // This constructs metadata shapes, not a physical movement proof.
        // The real MMAP/VMAP test below exercises actual queried evidence.
        let file =
            std::env::temp_dir().join(format!("wow-candidate-observation-{}", std::process::id()));
        std::fs::write(&file, b"fixture identity").unwrap();
        let assets = VisionAssetEvidence {
            origin_surface: None,
            assets: [(file.clone(), crate::terrain::asset_identity(&file).unwrap())]
                .into_iter()
                .collect(),
        };
        let make = |from: WorldPosition, to: Vec3, arrived: bool| {
            let mut route = planned_route(
                from.map,
                request.destination,
                vec![from.point, to],
                vec![None; 2],
            )
            .unwrap();
            route.connector_prefix_len = 2;
            route.replan_at_end = !arrived;
            CheckedGroundHorizon {
                generation: Arc::new(()),
                prepared: None,
                segment: route,
                endpoint: WorldPosition { point: to, ..from },
                continuation_hint: None,
                full_hint_cost: 4.,
                assets: assets.clone(),
                observation: Box::new(GroundProofObservation {
                    request: GroundStaticJoinRequest {
                        current: from,
                        ..request
                    },
                    negative: None,
                    directed_support: None,
                    directed_admission: None,
                    body_avoidance: None,
                    supported_prefix_blocker: None,
                }),
            }
        };
        let mut first = make(request.current, Vec3::new(1.5, 2., 3.), false);
        let o = GroundCandidateObservation::from_checked(request, Some(&first), None, false);
        assert_eq!(o.checked_strips, 1);
        assert_eq!(
            o.continuation,
            GroundObservedContinuation::Unknown(GroundContinuationUnknown::NotExamined)
        );
        let negative = GroundKnownNegative {
            request,
            key: GroundKnownNegativeKey {
                kind: GroundKnownNegativeKind::StaticBlocked,
                from: first.endpoint,
                to: Vec3::new(2., 2., 3.),
            },
            hole_support: None,
            assets: assets.clone(),
        };
        first.observation.negative = Some(Box::new(negative.clone()));
        let o = GroundCandidateObservation::from_checked(request, Some(&first), None, false);
        assert_eq!(
            o.continuation,
            GroundObservedContinuation::KnownNegative(negative.key)
        );
        // A distinct independently checked successor is stronger than the
        // discarded raw chord's old observation, but not global arrival.
        let second = make(first.endpoint, Vec3::new(2., 2.5, 3.), false);
        first.prepared = Some(Box::new(second));
        let o = GroundCandidateObservation::from_checked(request, Some(&first), None, false);
        assert_eq!(o.checked_strips, 2);
        assert_eq!(o.continuation, GroundObservedContinuation::PositiveTail);
        // A zero-step successor belongs only to the exact preceding endpoint.
        let terminal = first.prepared.as_mut().unwrap();
        let seam = GroundStaticJoinRequest {
            current: terminal.endpoint,
            ..request
        };
        let key = GroundKnownNegativeKey {
            kind: GroundKnownNegativeKind::SeparationOnly,
            from: seam.current,
            to: Vec3::new(2.5, 2.5, 3.),
        };
        let step = MovementStep {
            next: key.to,
            ground_heights: None,
            remaining: 3.,
            remaining_basis: RouteDistanceBasis::ThreeD,
            remaining_target: request.destination,
        };
        let mut diagnostic = GroundHorizonDiagnostic {
            separation: Some(GroundSeparationWitness {
                request: seam,
                step,
            }),
            observed_negative: Some(Box::new(GroundKnownNegative {
                request: seam,
                key,
                hole_support: None,
                assets: assets.clone(),
            })),
            ..Default::default()
        };
        assert!(!terminal.retain_zero_directed_obstruction(request, &diagnostic));
        diagnostic.checked_steps = 1;
        assert!(!terminal.retain_zero_directed_obstruction(seam, &diagnostic));
        diagnostic.checked_steps = 0;
        assert!(terminal.retain_zero_directed_obstruction(seam, &diagnostic));
        assert!(!terminal.has_loaded_hole());
        let observed = GroundCandidateObservation::from_checked(request, Some(&first), None, false);
        assert_eq!(observed.checked_strips, 2);
        assert_eq!(
            observed.continuation,
            GroundObservedContinuation::KnownNegative(key)
        );
        let flanks = MovementController::separation_flanks(key);
        assert_eq!(flanks.len(), 2);
        assert!(flanks[0].y > key.from.point.y && flanks[1].y < key.from.point.y);
        assert!(MovementController::separation_flanks(negative.key).is_empty());
        first.prepared = Some(Box::new(make(first.endpoint, request.destination, true)));
        assert_eq!(
            GroundCandidateObservation::from_checked(request, Some(&first), None, false)
                .continuation,
            GroundObservedContinuation::Arrived
        );
        let mut wrong = request;
        wrong.current.point.z += 3.;
        assert_eq!(
            GroundCandidateObservation::from_checked(wrong, Some(&first), None, false).continuation,
            GroundObservedContinuation::Unknown(GroundContinuationUnknown::ScopeMismatch)
        );
        wrong = request;
        wrong.context.character = 2;
        assert_eq!(
            GroundCandidateObservation::from_checked(wrong, Some(&first), None, false)
                .checked_strips,
            0
        );
        first
            .prepared
            .as_mut()
            .unwrap()
            .observation
            .request
            .current
            .point
            .x += 0.1;
        assert_eq!(
            GroundCandidateObservation::from_checked(request, Some(&first), None, false)
                .continuation,
            GroundObservedContinuation::Unknown(GroundContinuationUnknown::ScopeMismatch)
        );
        let diagnostic = GroundHorizonDiagnostic::default();
        assert_eq!(
            GroundCandidateObservation::from_checked(request, None, Some(&diagnostic), false)
                .continuation,
            GroundObservedContinuation::Unknown(GroundContinuationUnknown::Incomplete)
        );
        assert_eq!(
            GroundCandidateObservation::from_checked(request, Some(&first), None, true)
                .continuation,
            GroundObservedContinuation::Cancelled
        );
        let failed = GroundHorizonDiagnostic {
            observed_negative: Some(Box::new(GroundKnownNegative {
                request,
                key: GroundKnownNegativeKey {
                    kind: GroundKnownNegativeKind::StaticBlocked,
                    from: request.current,
                    to: Vec3::new(1.5, 2., 3.),
                },
                hole_support: None,
                assets: assets.clone(),
            })),
            ..Default::default()
        };
        let zero = GroundCandidateObservation::from_checked(request, None, Some(&failed), false);
        assert_eq!(zero.checked_strips, 0);
        assert!(matches!(
            zero.continuation,
            GroundObservedContinuation::KnownNegative(_)
        ));
        assert_eq!(
            GroundCandidateObservation::from_checked(wrong, None, Some(&failed), false)
                .continuation,
            GroundObservedContinuation::Unknown(GroundContinuationUnknown::Incomplete)
        );
        let mut conflicting = assets.clone();
        let (size, modified) = crate::terrain::asset_identity(&file).unwrap();
        assert!(!conflicting.collect([(file.clone(), (size + 1, modified))]));
        // Metadata-only localized admission token fence; the actual paced
        // fixture supplies independent physical and receipt evidence.
        let mut localized = make(request.current, Vec3::new(1.5, 2., 3.), false);
        localized.observation.body_avoidance = Some(Box::new(LocalizedBodyAvoidanceAdmission {
            request,
            assets: assets.clone(),
            graph_index: 1,
            occurrence: 2,
            crossing: [request.current.point, localized.endpoint.point],
            stitch: None,
        }));
        assert_eq!(
            localized.localized_body_avoidance_request(request.context, request.current),
            Some(request)
        );
        let mut different = request.context;
        different.stamp.ownership = different.stamp.ownership.next();
        assert!(
            localized
                .localized_body_avoidance_request(different, request.current)
                .is_none()
        );
        different = request.context;
        different.stamp.permission = different.stamp.permission.next();
        assert!(
            localized
                .localized_body_avoidance_request(different, request.current)
                .is_none()
        );
        different = request.context;
        different.stamp.movement = different.stamp.movement.next();
        assert!(
            localized
                .localized_body_avoidance_request(different, request.current)
                .is_none()
        );
        different = request.context;
        different.character += 1;
        assert!(
            localized
                .localized_body_avoidance_request(different, request.current)
                .is_none()
        );
        assert!(
            localized
                .localized_body_avoidance_request(
                    request.context,
                    WorldPosition {
                        map: 1,
                        ..request.current
                    }
                )
                .is_none()
        );
        // Separate incoming proof identity: stale stitch rejects the
        // optional localized candidate even while its own token remains current.
        let incoming_file =
            std::env::temp_dir().join(format!("wow-body-stitch-token-{}", std::process::id()));
        std::fs::write(&incoming_file, b"incoming exact identity").unwrap();
        let incoming = GroundCursorStitchProof {
            points: vec![request.current.point, localized.endpoint.point],
            assets: Arc::new(VisionAssetEvidence {
                origin_surface: None,
                assets: [(
                    incoming_file.clone(),
                    crate::terrain::asset_identity(&incoming_file).unwrap(),
                )]
                .into_iter()
                .collect(),
            }),
            revision: 7,
        };
        localized.bind_directed_rejoin_stitch(&incoming, 7.);
        assert!(!localized.has_directed_rejoin());
        assert!(localized.directed_rejoin_stitch_current(7, Some(7.)));
        assert!(!localized.directed_rejoin_stitch_current(8, Some(7.)));
        assert!(!localized.directed_rejoin_stitch_current(7, Some(7.01)));
        assert!(!localized.directed_rejoin_stitch_current(7, None));
        std::fs::remove_file(&incoming_file).unwrap();
        assert!(
            localized
                .localized_body_avoidance_request(request.context, request.current)
                .is_some()
        );
        assert!(!localized.directed_rejoin_stitch_current(7, Some(7.)));
        std::fs::remove_file(&file).unwrap();
        assert!(
            localized
                .localized_body_avoidance_request(request.context, request.current)
                .is_none()
        );
        assert!(
            !assets.current(),
            "captured evidence is not current permission"
        );
        let historical =
            GroundCandidateObservation::from_checked(request, None, Some(&failed), false);
        assert_eq!(
            historical.asset_current_at_comparison,
            GroundCandidateAssetObservation::CapturedAtProofNotRevalidated
        );
        assert!(matches!(
            historical.continuation,
            GroundObservedContinuation::KnownNegative(_)
        ));
        assert_eq!(
            GroundCandidateObservation::from_checked(request, None, None, false)
                .asset_current_at_comparison,
            GroundCandidateAssetObservation::NotCaptured
        );
    }

    #[test]
    fn connector_search_profiles_preserve_legacy_and_finite_ahead_bounds() {
        assert_eq!(LocalConnectorSearchProfile::Legacy.limits(), (64, 128));
        assert_eq!(
            LocalConnectorSearchProfile::AheadExactStatic.limits(),
            (160, 320)
        );
    }
    #[test]
    fn necessary_retreat_shoulder_rank_is_mirrored_and_recedes_blocker() {
        let origin = Vec3::new(0., 0., 0.);
        let blocker = Vec3::new(0.7, 0., 0.);
        let left = Vec3::new(-0.5, 0.4, 0.);
        let right = Vec3::new(-0.4, -0.2, 0.);
        let score = |p| necessary_retreat_lateral_score(origin, 0., blocker, p).unwrap();
        assert!(score(left) > score(right));
        let mirror = |p: Vec3| Vec3::new(p.x, -p.y, p.z);
        assert_eq!(score(left), score(mirror(left)));
        assert_eq!(score(right), score(mirror(right)));
        assert!(
            necessary_retreat_lateral_score(origin, 0., blocker, Vec3::new(0.3, 0.4, 0.)).is_none()
        );
    }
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
        if cancelled() {
            return Err("cancelled".into());
        }
        controller
            .validate_grounded_waypoint(start)
            .map_err(|_| "unproven_start_ground".to_owned())?;
        let plan = controller
            .plan_route_cancellable(start, leg.destination, cancelled)
            .map_err(|_| "route_unavailable".to_owned())?;
        checked_entrance_pilot_plan(controller, start, leg, plan, cancelled)
    }

    fn checked_entrance_pilot_plan(
        controller: &MovementController,
        start: WorldPosition,
        leg: PilotLeg<'_>,
        plan: PlannedRoute,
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
        let a = pose(-1., 0., 0.);
        let on = pose(0., 0., 0.);
        let b = pose(1., 0., 0.);
        assert!(!crosses_exact_ground_portal(&[a, on], portal));
        assert!(!crosses_exact_ground_portal(&[on, b], portal));
        assert!(!crosses_exact_ground_portal(&[a, on, a], portal));
        assert!(crosses_exact_ground_portal(&[a, on, b], portal));
        assert!(crosses_exact_ground_portal(&[b, on, a], portal));
        assert!(crosses_exact_ground_portal(
            &[a, on, pose(0., 0.5, 0.), b],
            portal
        ));
        assert!(!crosses_exact_ground_portal(
            &[a, on, pose(0., 2., 0.), b],
            portal
        ));
        assert!(!crosses_exact_ground_portal(
            &[a, pose(0., 0., 5.), b],
            portal
        ));
        assert!(!crosses_exact_ground_portal(
            &[a, WorldPosition { map: 1, ..b }],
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
    #[ignore = "requires verified deployed assets and temporary generated Abbey entrance catalog; offline static route proof only"]
    fn abbey_catalog_route_to_observed_giver_checks_portal_floor_and_interaction() {
        use crate::environment::{EnvironmentSource, LocalEnvironment};
        let (mut controller, tables) = abbey_pilot_assets();
        let path = std::path::PathBuf::from(
            std::env::var_os("WOW_ENTRANCE_CATALOG_OUTPUT").expect("temporary catalog path"),
        );
        let catalog: EntranceCatalog =
            serde_json::from_reader(std::fs::File::open(path).unwrap()).unwrap();
        controller.entrance_catalog = Some(std::sync::Arc::new(catalog));
        // Exact observed entry 197 pose and the actual selected interaction
        // approach from the 17:59 incident, not invented waypoints.
        let giver = WorldPosition {
            map: 0,
            point: Vec3::new(-8902.59, -162.606, 82.0223),
            orientation: 2.042_04,
        };
        let goal = Vec3::new(-8903.498, -160.82399, 82.18176);
        let goal_pose = WorldPosition {
            point: goal,
            ..giver
        };
        let giver_environment = controller.local_environment(giver, &tables);
        assert!(giver_environment.is_fresh(Instant::now(), giver));
        assert_eq!(giver_environment.environment, LocalEnvironment::Indoor);
        assert_eq!(giver_environment.source, EnvironmentSource::WmoGroup);
        let goal_surface = controller
            .ground_surface_identity(goal_pose)
            .expect("grounded approach floor");
        let mut failures = Vec::new();
        for (label, origin) in [
            (
                "login",
                WorldPosition {
                    map: 0,
                    point: Vec3::new(-8915.199, -139.61145, 81.39169),
                    orientation: -2.7960963,
                },
            ),
            (
                "west",
                WorldPosition {
                    map: 0,
                    point: Vec3::new(-8950.458, -133.38518, 83.54895),
                    orientation: 0.16658098,
                },
            ),
            (
                "wall",
                WorldPosition {
                    map: 0,
                    point: Vec3::new(-8917.705, -141.16446, 80.78252),
                    orientation: 0.679023,
                },
            ),
        ] {
            let check = (|| -> Result<(), String> {
                let environment = controller.local_environment(origin, &tables);
                eprintln!(
                    "Abbey {label}: origin={origin:?} environment={:?} source={:?}",
                    environment.environment, environment.source
                );
                let hints = controller.entrance_hints_for_giver(
                    origin,
                    goal,
                    0.6,
                    (giver, 3.75),
                    &tables,
                    &|| false,
                );
                if hints.is_empty() {
                    return Err("no anchored, current entrance hint".into());
                }
                let mut errors = Vec::new();
                for hint in hints {
                    let result = (|| -> Result<(), String> {
                        let plan = controller
                            .plan_entrance_hint(origin, goal, hint, &|| false)
                            .map_err(|e| format!("portal route: {e:?}"))?;
                        let endpoint = *plan.points().last().ok_or("empty plan")?;
                        let end = WorldPosition {
                            point: endpoint,
                            ..origin
                        };
                        if endpoint.distance(goal) > 0.6
                            || endpoint.distance(giver.point) > 3.75
                            || controller.ground_surface_identity(end) != Some(goal_surface)
                        {
                            return Err(
                                "planned endpoint not on exact approach floor and turn-in envelope"
                                    .into(),
                            );
                        }
                        eprintln!(
                            "Abbey {label}: planner proved exact portal and interior approach endpoint {endpoint:?}"
                        );
                        let actual = checked_entrance_pilot_plan(
                            &controller,
                            origin,
                            PilotLeg {
                                destination: goal,
                                range: 0.6,
                                max_steps: 512,
                                max_length: 256.,
                                environment: None,
                                contact_endpoint: None,
                            },
                            plan,
                            &|| false,
                        )?;
                        let end = *actual.last().ok_or("empty checked path")?;
                        let environment = controller.local_environment(end, &tables);
                        if !hint.crossed_by(&actual)
                            || !environment.is_fresh(Instant::now(), end)
                            || environment.environment != LocalEnvironment::Indoor
                            || environment.source != EnvironmentSource::WmoGroup
                            || controller.ground_surface_identity(end) != Some(goal_surface)
                            || end.point.distance(giver.point) > 3.75
                        {
                            return Err(
                                "checked path lacked exact portal/interior floor/interaction proof"
                                    .into(),
                            );
                        }
                        eprintln!(
                            "Abbey {label}: checked static path steps={} endpoint={end:?}",
                            actual.len() - 1
                        );
                        Ok(())
                    })();
                    match result {
                        Ok(()) => return Ok(()),
                        Err(error) => errors.push(error),
                    }
                }
                Err(errors.join("; "))
            })();
            if let Err(error) = check {
                failures.push((label, error));
            }
        }
        assert!(
            failures.is_empty(),
            "Abbey full checked entrance proof missing: {failures:?}"
        );
    }

    // Test-only. Replay finite candidates against their retained objective,
    // but stop only at their own exact, physically checked endpoint. Do not
    // import a predicted endpoint, snap Z, or count route exhaustion as success.
    fn abbey_checked_finite_seam(
        c: &MovementController,
        pose: WorldPosition,
        objective: Vec3,
        plan: PlannedRoute,
    ) -> Result<Vec<WorldPosition>, String> {
        if !plan.requires_replan_at_end()
            || plan.destination != objective
            || plan.integrity_issue().is_some()
        {
            return Err(format!(
                "not finite retained-goal segment: replan={} destination={:?}",
                plan.requires_replan_at_end(),
                plan.destination
            ));
        }
        let end = *plan.points().last().ok_or("empty segment")?;
        let probe = c.isolated_probe(0.7);
        probe.install_route(plan, pose.point);
        let revision = probe
            .installed_route_revision()
            .ok_or("no route revision")?;
        let mut actual = vec![pose];
        for _ in 0..96 {
            let mut at = *actual.last().unwrap();
            if actual.len() > 1 && at.point == end {
                return Ok(actual);
            }
            let step = probe
                .next_step_with_3d_arrival(at, objective, 0.1, LocomotionMode::Ground, true)
                .map_err(|e| format!("seam {end:?} unavailable from {at:?}: {e:?}"))?
                .ok_or_else(|| format!("no strict step from {at:?} to seam {end:?}"))?;
            if at.point == step.next
                || probe.installed_route_revision() != Some(revision)
                || !probe.strictly_clear_ground_step(at, step.next)
                || actual.iter().any(|p| p.point == step.next)
            {
                return Err(format!("unchecked/repeated step at {at:?} before {end:?}"));
            }
            joined_replay_advance_pose(&mut at, step.next);
            actual.push(at);
        }
        Err("finite segment step bound".into())
    }

    fn abbey_staged_exterior(
        c: &MovementController,
        start: WorldPosition,
        leg: PilotLeg<'_>,
        label: &str,
        checked_doorway: impl Fn(WorldPosition) -> Result<Vec<WorldPosition>, String>,
    ) -> Result<Vec<WorldPosition>, String> {
        let exterior = leg.destination;
        let mut path = vec![start];
        for stage in 0..12 {
            let current = *path.last().unwrap();
            let direct_error = match checked_entrance_pilot_path(c, current, leg, &|| false) {
                Ok(onward) => {
                    if onward.first() != Some(&current) {
                        return Err("connector seam mismatch".into());
                    }
                    path.extend(onward.into_iter().skip(1));
                    let reached = *path.last().unwrap();
                    let doorway = checked_doorway(reached)?;
                    path.extend(doorway.into_iter().skip(1));
                    return Ok(path);
                }
                Err(error) => error,
            };
            eprintln!("Abbey staged {label}: stage={stage} direct exterior error={direct_error}");
            // A positively replayed seam already on the exact entry polygon
            // can independently re-anchor the same entrance hint. It is not
            // arrival at the catalog side point: the subsequent full route
            // must still pass checked execution and cross the actual boundary.
            if path.len() > 1
                && let Some((surface, tables, expected)) = leg.contact_endpoint
                && c.ground_surface_identity(current) == Some(surface)
            {
                let evidence = c.local_environment(current, tables);
                if evidence.is_fresh(Instant::now(), current)
                    && evidence.environment == expected
                    && evidence.source != crate::environment::EnvironmentSource::Unknown
                {
                    match checked_doorway(current) {
                        Ok(onward) => {
                            eprintln!(
                                "Abbey staged {label}: re-anchored verified doorway at actual seam {:?}",
                                current.point
                            );
                            path.extend(onward.into_iter().skip(1));
                            return Ok(path);
                        }
                        Err(error) => {
                            eprintln!("Abbey staged {label}: re-anchored doorway rejected: {error}")
                        }
                    }
                }
            }
            let request = GroundStaticJoinRequest {
                context: GroundPreviewContext {
                    stamp: ValidityStamp::default(),
                    character: 3200,
                },
                current,
                destination: exterior,
                maximum_step: 0.7,
                acceptable_range: 0.1,
                use_3d_arrival: true,
            };
            let raw = c
                .plan_route_cancellable(current, exterior, &|| false)
                .map_err(|e| format!("stage {stage} no raw exterior plan {e:?}"))?;
            let (_, blocked) = c.preview_ground_bypass_candidate(&raw, request, false, &|| false);
            // The strict ordinary connector can reject a first Separating
            // step even at a previously checked outdoor contact. Require the
            // existing exact separation witness and current asset recheck.
            // We do not promote Separating to an ordinary doorway proof:
            // only a different strictly Clear step plus fully Clear onward
            // path can complete this test.
            if blocked.is_none()
                && path.len() > 1
                && let Some((entry_surface, tables, expected)) = leg.contact_endpoint
                && c.ground_surface_identity(current) == Some(entry_surface)
            {
                let mut separation = GroundHorizonDiagnostic::default();
                let horizon = c.checked_ground_horizon_observed(
                    &raw,
                    request,
                    &|| false,
                    |_, _| true,
                    &mut separation,
                );
                eprintln!(
                    "Abbey staged {label} stage={stage} typed separation diagnostic: {:?}",
                    separation
                );
                if horizon.is_none()
                    && let Some(witness) = separation.separation
                {
                    let clear_alternate = |candidate: &PlannedRoute,
                                           expected_step: Vec3|
                     -> Option<Vec<WorldPosition>> {
                        let probe = c.isolated_probe(0.7);
                        if candidate.integrity_issue().is_some() {
                            return None;
                        }
                        probe.install_route(candidate.clone(), current.point);
                        let revision = probe.installed_route_revision()?;
                        let actual = probe
                            .next_step(current, candidate.destination, 0.05, LocomotionMode::Ground)
                            .ok()??;
                        // Match the actual step from the typed recovery
                        // planner, not a projected recovery goal.
                        if actual.next != expected_step
                            || probe.installed_route_revision() != Some(revision)
                            || !probe.strictly_clear_ground_step(current, actual.next)
                            || path.iter().any(|p| p.point == actual.next)
                        {
                            return None;
                        }
                        let mut endpoint = current;
                        joined_replay_advance_pose(&mut endpoint, actual.next);
                        let evidence = c.local_environment(endpoint, tables);
                        if !evidence.is_fresh(Instant::now(), endpoint)
                            || evidence.environment != expected
                            || evidence.source == crate::environment::EnvironmentSource::Unknown
                            || c.ground_surface_identity(endpoint) != Some(entry_surface)
                        {
                            return None;
                        }
                        let onward = checked_doorway(endpoint)
                            .inspect_err(|e| {
                                eprintln!(
                                    "Abbey {label}: Clear alternate {endpoint:?}, onward rejected {e}"
                                );
                            })
                            .ok()?;
                        if onward.first() != Some(&endpoint)
                            || !probe.strictly_clear_ground_step(current, actual.next)
                        {
                            return None;
                        }
                        let mut result = vec![current];
                        result.extend(onward);
                        Some(result)
                    };
                    let selected = std::cell::RefCell::new(None);
                    let recovery = c
                        .plan_separation_recovery(
                            witness,
                            request.context,
                            current,
                            exterior,
                            &|| false,
                            |candidate, next| {
                                if let Some(chain) = clear_alternate(candidate, next) {
                                    selected.replace(Some((candidate.clone(), next, chain)));
                                    true
                                } else {
                                    false
                                }
                            },
                        )
                        .map_err(|e| format!("typed separation recovery: {e:?}"))?;
                    if let Some((_, accepted)) = recovery
                        && let Some((proof, next, _)) = selected.into_inner()
                        && accepted.same_admission_candidate(&proof)
                        && let Some(chain) = clear_alternate(&accepted, next)
                    {
                        eprintln!(
                            "Abbey {label}: typed separation found strictly Clear alternate {next:?}, proved exact full doorway onward"
                        );
                        path.extend(chain.into_iter().skip(1));
                        return Ok(path);
                    }
                    eprintln!(
                        "Abbey {label}: no typed separation recovery with a strictly Clear alternate and fully proved onward doorway"
                    );
                }
            }
            let diagnostics = std::cell::RefCell::new(Vec::new());
            let segment = |p: &PlannedRoute| -> Option<Vec<WorldPosition>> {
                let horizon = c.checked_ground_horizon(p, request, &|| false, |_, _| true)?;
                if !horizon.captured_assets_current() {
                    return None;
                }
                let replay =
                    abbey_checked_finite_seam(c, current, exterior, horizon.segment.clone());
                match replay {
                    Ok(chain)
                        if horizon.captured_assets_current()
                            && chain.first() == Some(&current)
                            && chain.last().is_some_and(|s| {
                                s.point == horizon.endpoint.point
                                    && !path.iter().any(|p| p.point == s.point)
                            }) =>
                    {
                        Some(chain)
                    }
                    other => {
                        diagnostics.borrow_mut().push(format!(
                            "end={:?} replan={} exact={:?}",
                            horizon.endpoint.point,
                            horizon.segment.requires_replan_at_end(),
                            other.as_ref().map(|p| p.last())
                        ));
                        None
                    }
                }
            };
            let mut next = segment(&raw);
            if next.is_none()
                && let Some(blocked) = blocked.as_ref()
            {
                let checked = c
                    .plan_local_bypass_admitted(
                        blocked,
                        &|| false,
                        |_, _| true,
                        |_| true,
                        |p| segment(p).is_some(),
                    )
                    .map_err(|e| format!("stage {stage} bypass: {e:?}"))?;
                if let Some(accepted) = checked {
                    next = segment(&accepted.plan);
                }
            }
            // Missing support is distinct from a static collision witness.
            // Request the existing bounded, individually proved progress
            // connector only at that actual failure, without widening the
            // static bypass gate or inventing support for the blocked edge.
            if next.is_none() && blocked.is_none() && path.len() > 1 {
                let mut miss = GroundHorizonDiagnostic::default();
                let failed = c
                    .checked_ground_horizon_observed(
                        &raw,
                        request,
                        &|| false,
                        |_, _| true,
                        &mut miss,
                    )
                    .is_none();
                let missing_support = failed
                    && miss.step_geometry.as_ref().is_some_and(|e| {
                        e["assessment"] == "blocked"
                            && e["static_clearance"] == "unknown"
                            && e["static_blocker"].is_null()
                    });
                if missing_support {
                    let reverses = |plan: &PlannedRoute| {
                        let prior = path[path.len() - 2].point;
                        let Some(next) =
                            plan.points().iter().copied().find(|p| *p != current.point)
                        else {
                            return true;
                        };
                        let (a, b) = (current.point.x - prior.x, current.point.y - prior.y);
                        let (x, y) = (next.x - current.point.x, next.y - current.point.y);
                        a * x + b * y < -0.65 * a.hypot(b) * x.hypot(y)
                    };
                    let candidate = |plan: &PlannedRoute| {
                        if reverses(plan) {
                            return None;
                        }
                        let chain =
                            abbey_checked_finite_seam(c, current, exterior, plan.clone()).ok()?;
                        if chain
                            .iter()
                            .skip(1)
                            .any(|p| path.iter().any(|prior| prior.point == p.point))
                        {
                            return None;
                        }
                        if let Some((_, tables, expected)) = leg.contact_endpoint {
                            for pose in chain.iter().copied() {
                                let e = c.local_environment(pose, tables);
                                if e.environment != expected
                                    || !e.is_fresh(Instant::now(), pose)
                                    || e.source == crate::environment::EnvironmentSource::Unknown
                                    || c.ground_surface_identity(pose).is_none()
                                {
                                    return None;
                                }
                            }
                        }
                        Some(chain)
                    };
                    let progress = c.plan_progress_connector_with_history(
                        request,
                        &|| false,
                        |_, _| true,
                        |p| candidate(p).is_some(),
                        reverses,
                    );
                    if let Some(plan) = progress {
                        next = candidate(&plan);
                    }
                    eprintln!(
                        "Abbey {label}: unsupported frontier checked alternate={:?}",
                        next.as_ref().and_then(|path| path.last())
                    );
                }
            }
            let chain = next.ok_or_else(|| format!("stage {stage} from {:?}: no strict executable seam; static blocker={} candidate={:?}",current.point,blocked.is_some(),diagnostics.into_inner()))?;
            let reached = *chain.last().unwrap();
            if let Some((_, tables, expected)) = leg.contact_endpoint {
                let e = c.local_environment(reached, tables);
                if !e.is_fresh(Instant::now(), reached)
                    || e.environment != expected
                    || e.source == crate::environment::EnvironmentSource::Unknown
                    || c.ground_surface_identity(reached).is_none()
                {
                    return Err(format!(
                        "stage {stage} seam {:?} is not current outdoor ground: {:?}/{:?}",
                        reached.point, e.environment, e.source
                    ));
                }
            }
            eprintln!(
                "Abbey staged {label}: stage={stage} exact seam {:?} -> {:?}; exterior gap {} -> {} yd",
                current.point,
                reached.point,
                current.point.distance(exterior),
                reached.point.distance(exterior)
            );
            path.extend(chain.into_iter().skip(1));
        }
        Err("staged exterior path bound".into())
    }

    #[test]
    #[ignore = "requires verified real assets and generated Abbey entrance catalog; production prefix proof"]
    fn abbey_production_entry_prefix_preserves_goal_and_exact_recovery_contact() {
        use crate::environment::LocalEnvironment;
        let (mut c, tables) = abbey_pilot_assets();
        let catalog: EntranceCatalog = serde_json::from_reader(
            std::fs::File::open(std::env::var_os("WOW_ENTRANCE_CATALOG_OUTPUT").unwrap()).unwrap(),
        )
        .unwrap();
        c.entrance_catalog = Some(Arc::new(catalog));
        let start = WorldPosition {
            map: 0,
            point: Vec3::new(-8915.199, -139.61145, 81.39169),
            orientation: -2.7960963,
        };
        let giver = WorldPosition {
            map: 0,
            point: Vec3::new(-8902.59, -162.606, 82.0223),
            orientation: 2.04204,
        };
        let goal = Vec3::new(-8903.498, -160.82399, 82.0223);
        let request = GroundStaticJoinRequest {
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 3200,
            },
            current: start,
            destination: goal,
            maximum_step: 0.7,
            acceptable_range: 0.6,
            use_3d_arrival: true,
        };
        let hint =
            c.entrance_hints_for_giver(start, goal, 0.6, (giver, 3.75), &tables, &|| false)[0];
        assert!(
            c.plan_checked_entrance_prefix(
                request,
                hint,
                Some((giver, 3.75)),
                &tables,
                &|| true,
                |_, _| true,
                |_| true,
                |_| false
            )
            .is_none()
        );
        let prefix = c
            .plan_checked_entrance_prefix(
                request,
                hint,
                Some((giver, 3.75)),
                &tables,
                &|| false,
                |_, _| true,
                |_| true,
                |_| false,
            )
            .expect("production checked approach to verified entry");
        assert_eq!(prefix.destination, goal);
        assert!(prefix.requires_replan_at_end());
        let chain = abbey_checked_finite_seam(&c, start, goal, prefix)
            .expect("actual exact strict-prefix replay");
        let actual = *chain.last().unwrap();
        let exterior = hint.entry_point();
        assert!(actual.point.distance(exterior) < start.point.distance(exterior));
        assert_eq!(
            c.local_environment(actual, &tables).environment,
            LocalEnvironment::Outdoor
        );
        assert!(c.ground_surface_identity(actual).is_some());
        eprintln!(
            "production entrance approach retained original goal; checked actual contact={actual:?}"
        );
        let approach = GroundStaticJoinRequest {
            current: actual,
            destination: exterior,
            acceptable_range: 0.1,
            ..request
        };
        let direct = c
            .plan_route_cancellable(actual, exterior, &|| false)
            .unwrap();
        let mut diagnostic = GroundHorizonDiagnostic::default();
        // When the observed next step has the staged separating witness,
        // prove the same generic production recovery helper from the actual
        // contact. A different positive current path is kept separate.
        if c.checked_ground_horizon_observed(
            &direct,
            approach,
            &|| false,
            |_, _| true,
            &mut diagnostic,
        )
        .is_none()
            && let Some(witness) = diagnostic.separation
        {
            let recovery = c
                .plan_entrance_separation_preference(
                    witness,
                    GroundStaticJoinRequest {
                        current: actual,
                        ..request
                    },
                    exterior,
                    Some((giver, 3.75)),
                    &tables,
                    &|| false,
                    |_, _| true,
                    |_, next| !chain.iter().any(|pose| pose.point == next),
                )
                .unwrap()
                .expect("typed exact current Clear recovery + checked onward crossing");
            let probe = c.isolated_probe(0.7);
            probe.install_route(recovery.1, actual.point);
            let next = probe
                .next_step(actual, recovery.0, 0.05, LocomotionMode::Ground)
                .unwrap()
                .unwrap()
                .next;
            assert!(probe.strictly_clear_ground_step(actual, next));
            eprintln!(
                "production recovery independently verified at actual contact; next={next:?}"
            );
        }
        let actual_request = GroundStaticJoinRequest {
            current: actual,
            ..request
        };
        let normal = c.plan_route_cancellable(actual, goal, &|| false).unwrap();
        let mut normal_diagnostic = GroundHorizonDiagnostic::default();
        assert!(
            c.checked_ground_horizon_observed(
                &normal,
                actual_request,
                &|| false,
                |_, _| true,
                &mut normal_diagnostic
            )
            .is_none()
        );
        let typed = normal_diagnostic
            .separation
            .expect("actual semantic zero-positive separating witness");
        let prior = chain[chain.len() - 2].point;
        let preferred = c
            .plan_current_entrance_separation_preference(
                typed,
                actual_request,
                Some((giver, 3.75)),
                &tables,
                &|| false,
                |_, _| true,
                |_, next| {
                    !chain.iter().any(|pose| pose.point == next)
                        && !crate::route::route_reverses_heading(
                            &[actual.point, next],
                            (actual.point.x - prior.x, actual.point.y - prior.y),
                        )
                },
            )
            .unwrap()
            .expect("actual semantic witness reanchors entry-aligned preferred recovery");
        let probe = c.isolated_probe(0.7);
        probe.install_route(preferred.1, actual.point);
        let step = probe
            .next_step(actual, preferred.0, 0.05, LocomotionMode::Ground)
            .unwrap()
            .unwrap();
        assert!(probe.strictly_clear_ground_step(actual, step.next));
        assert!(!crate::route::route_reverses_heading(
            &[actual.point, step.next],
            (actual.point.x - prior.x, actual.point.y - prior.y)
        ));
        eprintln!(
            "normal semantic witness, verified actual entry-aligned departure: {:?}",
            step.next
        );
        // Full normal scheduler acceptance remains the separate paced McBride
        // replay; this test does not infer an authoritative crossing/arrival.
    }

    #[test]
    #[ignore = "requires generated entrance catalog and real Abbey assets"]
    fn recorded_wall_approach_replays_catalogued_contact_without_straight_line_progress() {
        let (c, tables) = abbey_pilot_assets();
        let current = WorldPosition {
            map: 0,
            point: Vec3::new(-8917.705, -141.16446, 80.78252),
            orientation: 0.679023,
        };
        let giver = WorldPosition {
            map: 0,
            point: Vec3::new(-8902.59, -162.606, 82.0223),
            orientation: 2.04204,
        };
        let destination = Vec3::new(-8903.498, -160.82399, 82.0223);
        let request = GroundStaticJoinRequest {
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 3200,
            },
            current,
            destination,
            maximum_step: 0.7,
            acceptable_range: 0.6,
            use_3d_arrival: true,
        };
        let hint =
            c.entrance_hints_for_giver(current, destination, 0.6, (giver, 3.75), &tables, &|| {
                false
            })[0];
        let plan = c
            .plan_checked_entrance_prefix(
                request,
                hint,
                Some((giver, 3.75)),
                &tables,
                &|| false,
                |_, _| true,
                |_| true,
                |_| false,
            )
            .expect("actual strict crossing continuation from blocked outside wall");
        assert!(plan.targets(destination) && plan.requires_replan_at_end());
        let path = abbey_checked_finite_seam(&c, current, destination, plan)
            .expect("physical execution with strict per-step clearance and exact contacts");
        assert_eq!(path[0], current);
        assert!(
            path.iter()
                .any(|p| checked_horizon_contact_matches(p.point, hint.entry_point()))
        );
        assert!(hint.crossed_by(&path));
        let end = *path.last().unwrap();
        assert_eq!(
            c.local_environment(end, &tables).environment,
            crate::environment::LocalEnvironment::Indoor
        );
        assert!(c.ground_surface_identity(end).is_some());
        assert!(end.point.distance(destination) > request.acceptable_range);
    }

    #[test]
    #[ignore = "requires verified real assets and temporary generated Abbey catalog; strict exterior contact probe"]
    fn abbey_catalog_staged_exterior_exact_seams_and_giver_floor() {
        use crate::environment::LocalEnvironment;
        let (mut controller, tables) = abbey_pilot_assets();
        let catalog: EntranceCatalog = serde_json::from_reader(
            std::fs::File::open(std::env::var_os("WOW_ENTRANCE_CATALOG_OUTPUT").unwrap()).unwrap(),
        )
        .unwrap();
        controller.entrance_catalog = Some(Arc::new(catalog));
        let giver = WorldPosition {
            map: 0,
            point: Vec3::new(-8902.59, -162.606, 82.0223),
            orientation: 2.042_04,
        };
        let goal = Vec3::new(-8903.498, -160.82399, 82.18176);
        let mut failures = Vec::new();
        for (label, origin) in [
            (
                "login",
                WorldPosition {
                    map: 0,
                    point: Vec3::new(-8915.199, -139.61145, 81.39169),
                    orientation: -2.7960963,
                },
            ),
            (
                "west",
                WorldPosition {
                    map: 0,
                    point: Vec3::new(-8950.458, -133.38518, 83.54895),
                    orientation: 0.16658098,
                },
            ),
            (
                "wall",
                WorldPosition {
                    map: 0,
                    point: Vec3::new(-8917.705, -141.16446, 80.78252),
                    orientation: 0.679023,
                },
            ),
        ] {
            let result = (|| -> Result<(), String> {
                let hints = controller.entrance_hints_for_giver(
                    origin,
                    goal,
                    0.6,
                    (giver, 3.75),
                    &tables,
                    &|| false,
                );
                let hint = *hints.first().ok_or("no current anchored hint")?;
                let exterior = hint.entry_point();
                let surface = controller
                    .ground_surface_identity(WorldPosition {
                        point: exterior,
                        ..origin
                    })
                    .ok_or("exterior surface unavailable")?;
                let leg = PilotLeg::range(exterior, 0.1, 256, 128.).surface(
                    surface,
                    &tables,
                    LocalEnvironment::Outdoor,
                );
                let checked_doorway =
                    |reached: WorldPosition| -> Result<Vec<WorldPosition>, String> {
                        let revalidated = controller.entrance_hints_for_giver(
                            reached,
                            goal,
                            0.6,
                            (giver, 3.75),
                            &tables,
                            &|| false,
                        );
                        let hint = *revalidated
                            .iter()
                            .find(|candidate| candidate.entry_point() == exterior)
                            .ok_or(
                                "same entrance hint unavailable at actual checked exterior contact",
                            )?;
                        let plan = controller
                            .plan_entrance_hint(reached, goal, hint, &|| false)
                            .map_err(|e| format!("doorway and interior plan: {e:?}"))?;
                        let onward = checked_entrance_pilot_plan(
                            &controller,
                            reached,
                            PilotLeg::range(goal, 0.6, 256, 128.),
                            plan,
                            &|| false,
                        )?;
                        let end = *onward.last().ok_or("empty interior proof")?;
                        let environment = controller.local_environment(end, &tables);
                        let expected_floor = controller
                            .ground_surface_identity(WorldPosition {
                                point: goal,
                                ..giver
                            })
                            .ok_or("expected giver approach floor unavailable")?;
                        if onward.first() != Some(&reached)
                            || !hint.crossed_by(&onward)
                            || environment.source != crate::environment::EnvironmentSource::WmoGroup
                            || environment.environment != LocalEnvironment::Indoor
                            || !environment.is_fresh(Instant::now(), end)
                            || controller.ground_surface_identity(end) != Some(expected_floor)
                            || end.point.distance(giver.point) > 3.75
                        {
                            return Err(
                                "doorway/interior floor or interaction proof missing".into()
                            );
                        }
                        Ok(onward)
                    };
                let path = abbey_staged_exterior(&controller, origin, leg, label, checked_doorway)?;
                let end = *path.last().ok_or("empty full proof")?;
                assert_eq!(path.first(), Some(&origin));
                eprintln!(
                    "Abbey exterior {label}: complete static exterior-to-doorway-to-interior proof {end:?}"
                );
                Ok(())
            })();
            if let Err(error) = result {
                failures.push((label, error));
            }
        }
        assert!(
            failures.is_empty(),
            "Abbey exterior contact proof incomplete: {failures:?}"
        );
    }

    #[test]
    #[ignore = "requires verified real assets and temporary generated Abbey catalog; strict exterior contact probe"]
    fn abbey_catalog_checked_exterior_contact_probe() {
        use crate::environment::LocalEnvironment;
        let (mut controller, tables) = abbey_pilot_assets();
        let catalog: EntranceCatalog = serde_json::from_reader(
            std::fs::File::open(std::env::var_os("WOW_ENTRANCE_CATALOG_OUTPUT").unwrap()).unwrap(),
        )
        .unwrap();
        controller.entrance_catalog = Some(Arc::new(catalog));
        let giver = WorldPosition {
            map: 0,
            point: Vec3::new(-8902.59, -162.606, 82.0223),
            orientation: 2.042_04,
        };
        let goal = Vec3::new(-8903.498, -160.82399, 82.18176);
        let mut failures = Vec::new();
        for (label, origin) in [
            (
                "login",
                WorldPosition {
                    map: 0,
                    point: Vec3::new(-8915.199, -139.61145, 81.39169),
                    orientation: -2.7960963,
                },
            ),
            (
                "west",
                WorldPosition {
                    map: 0,
                    point: Vec3::new(-8950.458, -133.38518, 83.54895),
                    orientation: 0.16658098,
                },
            ),
            (
                "wall",
                WorldPosition {
                    map: 0,
                    point: Vec3::new(-8917.705, -141.16446, 80.78252),
                    orientation: 0.679023,
                },
            ),
        ] {
            let result = (|| -> Result<(), String> {
                let hints = controller.entrance_hints_for_giver(
                    origin,
                    goal,
                    0.6,
                    (giver, 3.75),
                    &tables,
                    &|| false,
                );
                let hint = *hints.first().ok_or("no current anchored hint")?;
                let exterior = hint.entry_point();
                let surface = controller
                    .ground_surface_identity(WorldPosition {
                        point: exterior,
                        ..origin
                    })
                    .ok_or("exterior surface unavailable")?;
                let leg = PilotLeg::range(exterior, 0.1, 256, 128.).surface(
                    surface,
                    &tables,
                    LocalEnvironment::Outdoor,
                );
                let strict_path = |start, plan| {
                    checked_entrance_pilot_plan(&controller, start, leg, plan, &|| false)
                };
                let strict_direct =
                    |start| checked_entrance_pilot_path(&controller, start, leg, &|| false);
                let direct = strict_direct(origin);
                eprintln!(
                    "Abbey exterior {label}: direct={:?}",
                    direct.as_ref().map(|path| path.last())
                );
                let exterior_path = match direct {
                    Ok(path) => path,
                    Err(_) => {
                        let request = GroundStaticJoinRequest {
                            context: GroundPreviewContext {
                                stamp: ValidityStamp::default(),
                                character: 3200,
                            },
                            current: origin,
                            destination: exterior,
                            maximum_step: 0.7,
                            acceptable_range: 0.1,
                            use_3d_arrival: true,
                        };
                        let raw = controller
                            .plan_route_cancellable(origin, exterior, &|| false)
                            .map_err(|e| format!("exterior planner {e:?}"))?;
                        let (preview, blocked) = controller.preview_ground_bypass_candidate(
                            &raw,
                            request,
                            false,
                            &|| false,
                        );
                        let mut diagnostic = GroundHorizonDiagnostic::default();
                        let strict = controller.checked_ground_horizon_observed(
                            &raw,
                            request,
                            &|| false,
                            |_, _| true,
                            &mut diagnostic,
                        );
                        eprintln!(
                            "Abbey exterior {label}: direct prefix={:?}, block witness={}, horizon={:?}, first-step evidence={:?}",
                            preview.as_ref().map(|_| "positive"),
                            blocked.is_some(),
                            strict.as_ref().map(|proof| proof.endpoint),
                            diagnostic.step_geometry
                        );
                        // The existing bypass builder must find a complete strict
                        // exterior leg, not merely a positive first segment.
                        let checked = std::cell::RefCell::new(None);
                        if let Some(blocked) = blocked.as_ref() {
                            let _ = controller.plan_local_bypass_admitted(
                                blocked,
                                &|| false,
                                |_, _| true,
                                |_| true,
                                |plan| {
                                    if let Ok(path) = strict_path(origin, plan.clone()) {
                                        checked.replace(Some(path));
                                        true
                                    } else {
                                        false
                                    }
                                },
                            );
                        }
                        let path = checked.into_inner();
                        eprintln!(
                            "Abbey exterior {label}: complete checked bypass={}",
                            path.is_some()
                        );
                        if let Some(path) = path {
                            path
                        } else {
                            // Existing short obstruction recovery is still
                            // subjected to an independent strict Clear check;
                            // no Separating escape is promoted to ordinary ground.
                            let accepted = std::cell::RefCell::new(None);
                            if blocked.is_some() || diagnostic.separation.is_some() {
                                let heading = (exterior.y - origin.point.y)
                                    .atan2(exterior.x - origin.point.x);
                                let _ = controller.plan_short_obstruction_recovery(
                                    origin,
                                    heading,
                                    &|| false,
                                    |plan, _| {
                                        let recovery_request = GroundStaticJoinRequest {
                                            destination: plan.destination,
                                            ..request
                                        };
                                        let Some(recovery) = controller.checked_ground_horizon(
                                            plan,
                                            recovery_request,
                                            &|| false,
                                            |_, _| true,
                                        ) else {
                                            return false;
                                        };
                                        if recovery.segment.requires_replan_at_end()
                                            || !recovery.captured_assets_current()
                                            || recovery.endpoint.point == origin.point
                                        {
                                            return false;
                                        }
                                        let Ok(onward) = strict_direct(recovery.endpoint) else {
                                            return false;
                                        };
                                        accepted.replace(Some(onward));
                                        true
                                    },
                                );
                            }
                            accepted.into_inner().ok_or("no existing strict exterior bypass or short recovery with positive onward contact")?
                        }
                    }
                };
                let reached = *exterior_path.last().ok_or("empty exterior proof")?;
                let revalidated = controller.entrance_hints_for_giver(
                    reached,
                    goal,
                    0.6,
                    (giver, 3.75),
                    &tables,
                    &|| false,
                );
                let hint = *revalidated
                    .first()
                    .ok_or("no entrance hint at checked exterior contact")?;
                let plan = controller
                    .plan_entrance_hint(reached, goal, hint, &|| false)
                    .map_err(|e| format!("doorway and interior plan: {e:?}"))?;
                let onward = checked_entrance_pilot_plan(
                    &controller,
                    reached,
                    PilotLeg::range(goal, 0.6, 256, 128.),
                    plan,
                    &|| false,
                )?;
                let end = *onward.last().ok_or("empty interior proof")?;
                let environment = controller.local_environment(end, &tables);
                if !hint.crossed_by(&onward)
                    || environment.environment != LocalEnvironment::Indoor
                    || !environment.is_fresh(Instant::now(), end)
                    || controller.ground_surface_identity(end)
                        != controller.ground_surface_identity(WorldPosition {
                            point: goal,
                            ..giver
                        })
                    || end.point.distance(giver.point) > 3.75
                {
                    return Err("doorway/interior floor or interaction proof missing".into());
                }
                eprintln!(
                    "Abbey exterior {label}: complete static exterior-to-doorway-to-interior proof {end:?}"
                );
                Ok(())
            })();
            if let Err(error) = result {
                failures.push((label, error));
            }
        }
        assert!(
            failures.is_empty(),
            "Abbey exterior contact proof incomplete: {failures:?}"
        );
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
            route_revision: controller.installed_route_revision(),
            map: 1,
            probes: Some(vec![[0.0; 3]; 3]),
            sample: None,
            assessment: None,
            static_clearance: None,
            static_blocker: None,
            shortened_for_static_obstruction: false,
            ground_contact_failure: None,
            exact_assets: None,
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
            Vec3::new(-6_487.901, 485.70422, 387.69275),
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
                    let step = probe.next_step_with_3d_arrival(
                        pose,
                        goal,
                        18.,
                        LocomotionMode::Ground,
                        true,
                    );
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

    // Diagnostic-only generator: derive transition contact candidates from a
    // full original goal route and actual asset-backed directed portal.
    // No previously successful contact coordinate is a seed or rank input.
    #[test]
    #[ignore = "requires deployed assets; generate directed goal-floor transition contacts"]
    fn generated_goal_floor_transition_contacts_from_full_corridor() {
        use crate::detour::{GoalConnection, SurfaceIdentity, SurfaceKind};
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let cases = [
            (
                "marryk_full",
                Vec3::new(-6150.69, 382.66635, 395.54282),
                0.11190445,
                Vec3::new(-6058.053, 387.79337, 393.2152),
            ),
            (
                "marryk_first_block",
                Vec3::new(-6133.918, 385.76337, 395.5425),
                0.17451139,
                Vec3::new(-6058.053, 387.79337, 393.2152),
            ),
            (
                "durnan_road",
                Vec3::new(-6196.882, 379.0652, 391.23016),
                0.,
                Vec3::new(-6058.379, 385.14322, 393.05124),
            ),
            (
                "durnan_upper",
                Vec3::new(-6089.253, 374.12634, 395.54214),
                -0.3474587,
                Vec3::new(-6058.379, 385.14322, 393.05124),
            ),
        ];
        for (label, point, orientation, goal) in cases {
            let c = lookahead_asset_controller(&root);
            let nav = c.navigation.as_ref().unwrap();
            let start = WorldPosition {
                map: 0,
                point,
                orientation,
            };
            let started = Instant::now();
            let stop = || started.elapsed() >= Duration::from_secs(12);
            let raw = match c.plan_route_cancellable(start, goal, &stop) {
                Ok(raw) if raw.integrity_issue().is_none() => raw,
                result => {
                    eprintln!("GENERATE {label} raw unavailable {result:?}");
                    continue;
                }
            };
            let physical = |point: Vec3, expected: SurfaceIdentity| -> Option<WorldPosition> {
                if stop() {
                    return None;
                }
                let agent = nav.ground_agent(start.map, &[[point.x, point.y, point.z]])?;
                let z = lock_recover(&c.floors).verified_support_height(
                    &c.vmaps_dir,
                    start.map,
                    point,
                    agent,
                )?;
                if (z - point.z).abs() > crate::vmap::FLOOR_MATCH_YARDS {
                    return None;
                }
                let pose = WorldPosition {
                    point: Vec3::new(point.x, point.y, z),
                    ..start
                };
                let sample = nav.local_geometry_sample(start.map, &[[point.x, point.y, z]])?;
                let surface = sample.exact_surfaces.first().copied().flatten()?;
                (surface.kind == SurfaceKind::Ground
                    && surface.identity == expected
                    && nav.exact_ground_support_current(
                        start.map,
                        &[[point.x, point.y, z]],
                        &[surface],
                        &stop,
                    ))
                .then_some(pose)
            };
            let mut transitions = Vec::new();
            for (index, (points, surfaces)) in raw
                .points
                .windows(2)
                .zip(raw.surfaces.windows(2))
                .enumerate()
            {
                let (Some(a), Some(b)) = (surfaces[0], surfaces[1]) else {
                    continue;
                };
                if a.kind == SurfaceKind::Ground
                    && b.kind == SurfaceKind::Ground
                    && a.identity != b.identity
                {
                    let pair = [a.identity, b.identity];
                    if transitions
                        .last()
                        .is_none_or(|(_, previous, _)| *previous != pair)
                    {
                        transitions.push((index, pair, points[0]));
                    }
                }
            }
            // Survey actual ordered corridor anchors nearest to the
            // destination floor, not the current player's local radius.
            // One existing cached local survey around the last eligible
            // upper-to-lower transition covers nearby directed edges.
            let Some((anchor_idx, _, anchor_point)) = transitions
                .iter()
                .rev()
                .find(|(index, _, p)| {
                    p.z > goal.z && raw.points.get(*index + 1).is_some_and(|n| n.z < p.z)
                })
                .or_else(|| transitions.last())
            else {
                continue;
            };
            let survey = match nav.local_ground_portals(
                WorldPosition {
                    point: *anchor_point,
                    ..start
                },
                35.,
                &stop,
            ) {
                Ok(s) => s,
                Err(error) => {
                    eprintln!("GENERATE {label} survey unavailable {error:?}");
                    continue;
                }
            };
            eprintln!(
                "GENERATE {label} raw_cost={:?} transition_count={} survey_anchor_index={anchor_idx} anchor={anchor_point:?} portal_count={} complete={}",
                raw.measurements(start),
                transitions.len(),
                survey.portals.len(),
                survey.complete
            );
            type GeneratedContact = (
                usize,
                WorldPosition,
                WorldPosition,
                [SurfaceIdentity; 2],
                [Vec3; 2],
                f32,
                WorldPosition,
                Option<WorldPosition>,
                bool,
            );
            let mut generated: Vec<GeneratedContact> = Vec::new();
            for (index, pair, _) in &transitions {
                if stop() {
                    break;
                }
                for portal in &survey.portals {
                    let direction = if portal.surfaces == *pair {
                        0
                    } else if portal.surfaces == [pair[1], pair[0]] {
                        1
                    } else {
                        continue;
                    };
                    let Some(upper) = physical(portal.sides[direction].point, pair[0]) else {
                        continue;
                    };
                    let Some(lower) = physical(portal.sides[1 - direction].point, pair[1]) else {
                        continue;
                    };
                    let drop = upper.point.z - lower.point.z;
                    if drop <= 0.01
                        || (lower.point.z - goal.z).abs() >= (upper.point.z - goal.z).abs()
                    {
                        continue;
                    }
                    let upstream = (0..=*index)
                        .rev()
                        .take_while(|&ordinal| {
                            raw.surfaces[ordinal].is_some_and(|surface| surface.identity == pair[0])
                        })
                        .filter_map(|ordinal| physical(raw.points[ordinal], pair[0]))
                        .last();
                    let wmo_contact = |pose: WorldPosition| {
                        let probe = lock_recover(&c.floors).area_floor(
                            &c.vmaps_dir,
                            pose.map,
                            pose.point,
                        )?;
                        let (z, area) = probe.contact?;
                        ((z - pose.point.z).abs() <= crate::vmap::FLOOR_MATCH_YARDS)
                            .then_some((area, probe.placement?))
                    };
                    let upstream_wmo = upstream.and_then(wmo_contact);
                    eprintln!(
                        "GENERATE {label} upstream index={index} contact={upstream:?} wmo={:?} upper_side={upper:?}",
                        upstream_wmo.as_ref().map(|(area, _)| area)
                    );
                    let [p, q] = portal.boundary;
                    let (tx, ty) = (q.x - p.x, q.y - p.y);
                    let length = tx.hypot(ty);
                    if length <= 0.1 {
                        continue;
                    }
                    let (nx, ny) = (
                        upper.point.x - (p.x + q.x) * 0.5,
                        upper.point.y - (p.y + q.y) * 0.5,
                    );
                    let normal = nx.hypot(ny);
                    if normal <= 0.1 {
                        continue;
                    }
                    eprintln!(
                        "GENERATE {label} descending index={index} pair={pair:?} boundary={:?} drop={drop}",
                        portal.boundary
                    );
                    // Bounded deterministic tangent/inward contact candidates.
                    for fraction in [0.15_f32, 0.35, 0.5, 0.65, 0.85] {
                        for inset in [0.4_f32, 0.8, 1.6, 2.4] {
                            if stop() {
                                break;
                            }
                            let sample = Vec3::new(
                                p.x + tx * fraction + nx / normal * inset,
                                p.y + ty * fraction + ny / normal * inset,
                                portal.sides[direction].point.z,
                            );
                            let Some(contact) = physical(sample, pair[0]) else {
                                continue;
                            };
                            if generated.iter().any(|(_, c, _, previous, _, _, _, _, _)| {
                                *previous == *pair && c.point.distance(contact.point) < 0.1
                            }) {
                                continue;
                            }
                            let same_wmo = upstream_wmo
                                .as_ref()
                                .zip(wmo_contact(contact).as_ref())
                                .is_some_and(|(before, current)| before == current);
                            generated.push((
                                *index,
                                contact,
                                lower,
                                *pair,
                                portal.boundary,
                                drop,
                                upper,
                                upstream,
                                same_wmo,
                            ));
                        }
                    }
                }
            }
            generated.sort_by(|a, b| {
                a.0.cmp(&b.0).then_with(|| {
                    start
                        .point
                        .distance(a.1.point)
                        .total_cmp(&start.point.distance(b.1.point))
                })
            });
            eprintln!(
                "GENERATE {label} contacts={} elapsed_ms={} cutoff={}",
                generated.len(),
                started.elapsed().as_millis(),
                stop()
            );
            let request = GroundStaticJoinRequest {
                context: GroundPreviewContext {
                    stamp: ValidityStamp::default(),
                    character: 1,
                },
                current: start,
                destination: goal,
                maximum_step: 0.7,
                acceptable_range: 0.6,
                use_3d_arrival: true,
            };
            // Diagnostic-only projection. Never claim future path points as
            // server observations. Reuse positive exact horizon proof at
            // the actual test origin/seams, and veto loops or reverse legs.
            let chain = |initial: &PlannedRoute,
                         initial_request: GroundStaticJoinRequest,
                         fresh: bool| {
                let mut path = vec![initial_request.current];
                let mut arc = 0_f32;
                let mut proof =
                    c.checked_ground_horizon(initial, initial_request, &stop, |_, _| true);
                let mut completed = 0;
                for _ in 0..4 {
                    let Some(segment) = proof.take() else {
                        break;
                    };
                    if stop() || segment.segment.points().first() != path.last().map(|p| &p.point) {
                        break;
                    }
                    let mut valid = true;
                    for &point in segment.segment.points().iter().skip(1) {
                        let current = path.last().unwrap().point;
                        let length = current.distance(point);
                        if !(length > 0. && length <= 0.71) {
                            valid = false;
                            break;
                        }
                        if path.len() >= 2 {
                            let before = path[path.len() - 2].point;
                            let (dx, dy) = (current.x - before.x, current.y - before.y);
                            let (ex, ey) = (point.x - current.x, point.y - current.y);
                            if dx * ex + dy * ey < -0.65 * dx.hypot(dy) * ex.hypot(ey) {
                                valid = false;
                                break;
                            }
                        }
                        if path
                            .iter()
                            .take(path.len().saturating_sub(5))
                            .any(|old| old.point.distance(point) < 0.85)
                        {
                            valid = false;
                            break;
                        }
                        arc += length;
                        path.push(WorldPosition {
                            point,
                            ..segment.endpoint
                        });
                    }
                    if !valid {
                        break;
                    }
                    completed += 1;
                    let endpoint = segment.endpoint;
                    if endpoint.point.distance(initial_request.destination)
                        <= initial_request.acceptable_range
                    {
                        break;
                    }
                    let next_request = GroundStaticJoinRequest {
                        current: endpoint,
                        ..initial_request
                    };
                    proof = segment.continuation_hint.as_ref().and_then(|hint| {
                        c.checked_ground_horizon(hint, next_request, &stop, |_, _| true)
                    });
                    if proof.is_none() && fresh {
                        proof = c
                            .plan_route_cancellable(endpoint, initial_request.destination, &stop)
                            .ok()
                            .filter(|raw| raw.integrity_issue().is_none())
                            .and_then(|raw| {
                                c.checked_ground_horizon(&raw, next_request, &stop, |_, _| true)
                            });
                    }
                }
                (path, arc, completed)
            };
            let mut qualified = Vec::new();
            for (index, contact, lower, pair, boundary, drop, upper, upstream, same_wmo) in
                generated.into_iter().take(48)
            {
                if stop() {
                    break;
                }
                // Actual strict contact-to-goal execution proof; require the
                // same finite directed boundary and lower support on the
                // independently checked horizon, not merely a graph link.
                let Ok(onward) = c.plan_route_cancellable(contact, goal, &stop) else {
                    continue;
                };
                if onward.integrity_issue().is_some() {
                    continue;
                }
                let (mut path, mut onward_arc, mut onward_strips) = chain(
                    &onward,
                    GroundStaticJoinRequest {
                        current: contact,
                        ..request
                    },
                    true,
                );
                let verifies = |path: &[WorldPosition]| {
                    crosses_exact_ground_portal(path, boundary)
                        && path.iter().skip(1).any(|&pose| {
                            c.ground_surface_identity(pose) == Some(pair[1])
                                && pose.point.z < contact.point.z
                        })
                };
                let mut onward_origin = contact;
                // If exact center does not certify the crossing, screen
                // distinct own-surface, same WMO contacts inside the original
                // stage arrival envelope; execution tests still require the
                // actual arrival pose and current proof.
                if !verifies(&path) {
                    for radius in [0.25_f32, 0.5] {
                        for heading in [0., 45., 90., 135., 180., 225., 270., 315.] {
                            if stop() {
                                break;
                            }
                            let (sin, cos) = (heading as f32).to_radians().sin_cos();
                            let sample = Vec3::new(
                                contact.point.x + radius * cos,
                                contact.point.y + radius * sin,
                                contact.point.z,
                            );
                            let Some(pose) = physical(sample, pair[0]) else {
                                continue;
                            };
                            if pose.point.distance(contact.point) > 0.6 {
                                continue;
                            }
                            let Ok(candidate) = c.plan_route_cancellable(pose, goal, &stop) else {
                                continue;
                            };
                            if candidate.integrity_issue().is_some() {
                                continue;
                            }
                            let (candidate_path, candidate_arc, candidate_strips) = chain(
                                &candidate,
                                GroundStaticJoinRequest {
                                    current: pose,
                                    ..request
                                },
                                true,
                            );
                            if verifies(&candidate_path) {
                                path = candidate_path;
                                onward_arc = candidate_arc;
                                onward_strips = candidate_strips;
                                onward_origin = pose;
                                break;
                            }
                        }
                        if verifies(&path) {
                            break;
                        }
                    }
                }
                let crossed = crosses_exact_ground_portal(&path, boundary);
                let lower_hit = path.iter().skip(1).any(|&pose| {
                    c.ground_surface_identity(pose) == Some(pair[1])
                        && pose.point.z < contact.point.z
                });
                let onward_endpoint = *path.last().unwrap();
                let connection = c.rank_goal_openings(
                    contact,
                    goal,
                    0.6,
                    Some(&onward),
                    &[onward_endpoint.point],
                    &stop,
                );
                let connected = connection
                    .iter()
                    .any(|candidate| candidate.connection == GoalConnection::Connected);
                let approach = match c.plan_route_cancellable(start, contact.point, &stop) {
                    Ok(p) if p.integrity_issue().is_none() => p,
                    _ => continue,
                };
                let Some(first) = c.checked_ground_horizon(
                    &approach,
                    GroundStaticJoinRequest {
                        destination: contact.point,
                        ..request
                    },
                    &stop,
                    |_, _| true,
                ) else {
                    continue;
                };
                let (approach_path, approach_arc, approach_strips) = chain(
                    &approach,
                    GroundStaticJoinRequest {
                        destination: contact.point,
                        ..request
                    },
                    false,
                );
                let approach_reached = approach_path
                    .last()
                    .is_some_and(|pose| pose.point.distance(contact.point) <= 0.6);
                let total = approach
                    .measurements(start)
                    .unwrap()
                    .planned_polyline
                    .three_d_yards
                    + onward
                        .measurements(contact)
                        .unwrap()
                        .planned_polyline
                        .three_d_yards;
                let upstream_delta = upstream.map_or(f32::INFINITY, |reference| {
                    (reference.point.z - contact.point.z).abs()
                });
                let upper_approach =
                    same_wmo && upstream.is_some() && contact.point.z >= upper.point.z;
                let score = serde_json::json!({"upper_side":upper,"upstream":upstream,"same_wmo":same_wmo,"upstream_height_delta":upstream_delta.is_finite().then_some(upstream_delta),"upper_approach":upper_approach,"label":label,"source":start,"goal":goal,"range":0.6,"index":index,"contact":contact,"upper":pair[0],"lower":pair[1],"boundary":boundary,"drop":drop,
                    "lower_support":lower,"crossed":crossed,"lower_hit":lower_hit,"connection":format!("{connection:?}"),"connected":connected,
                    "initial_endpoint":first.endpoint,"onward_endpoint":onward_endpoint,"onward_origin":onward_origin,"onward_strips":onward_strips,"onward_arc":onward_arc,"approach_strips":approach_strips,"approach_arc":approach_arc,"approach_reached":approach_reached,"raw_total":total});
                eprintln!("GENERATED CANDIDATE {score}");
                if crossed && lower_hit && total.is_finite() {
                    qualified.push((!upper_approach, upstream_delta, !connected, total, score));
                }
            }
            // Preserve original cost/connected rank and separately evaluate
            // the actual upstream approach contact rank. Unknown upstream
            // evidence is not a proof that a contact is unusable.
            let original = qualified
                .iter()
                .min_by(|a, b| a.2.cmp(&b.2).then_with(|| a.3.total_cmp(&b.3)))
                .map(|x| x.4.clone());
            eprintln!(
                "GENERATED ORIGINAL RANK {label} {}",
                serde_json::json!(original)
            );
            qualified.sort_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| a.1.total_cmp(&b.1))
                    .then_with(|| a.2.cmp(&b.2))
                    .then_with(|| a.3.total_cmp(&b.3))
            });
            assert!(survey.assets_current());
            let best = qualified.first().map(|x| &x.4);
            eprintln!(
                "GENERATED WINNER {label} {} qualified={} cutoff={} elapsed_ms={}",
                serde_json::json!(best),
                qualified.len(),
                stop(),
                started.elapsed().as_millis()
            );
        }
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
                    max_steps: Some(0),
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
        let deadline = limits.0.min(started + limits.1.min(FIXTURE_PLANNING_GUARD));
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
                    let batch_deadline = deadline.min(batch_started + FIXTURE_PLANNING_GUARD);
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
                        let deadline = Instant::now() + FIXTURE_PLANNING_GUARD;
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
                Some(FIXTURE_PLANNING_GUARD),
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
            Some(FIXTURE_PLANNING_GUARD),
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
            Some(FIXTURE_PLANNING_GUARD),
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
                    Some(FIXTURE_PLANNING_GUARD),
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
                    Some(FIXTURE_PLANNING_GUARD),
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
                Some(FIXTURE_PLANNING_GUARD),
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
        let request = GroundStaticJoinRequest {
            context,
            current: pose,
            destination: goal,
            maximum_step: 0.693_908,
            acceptable_range: 5.,
            use_3d_arrival: true,
        };
        let mut diagnostic = GroundHorizonDiagnostic::default();
        let checked = c.checked_ground_horizon_observed(
            &fresh,
            request,
            &|| false,
            |_, _| true,
            &mut diagnostic,
        );
        let observed = GroundCandidateObservation::from_checked(
            request,
            checked.as_ref(),
            Some(&diagnostic),
            false,
        );
        assert!(matches!(
            observed.continuation,
            GroundObservedContinuation::KnownNegative(GroundKnownNegativeKey {
                kind: GroundKnownNegativeKind::StaticBlocked,
                ..
            })
        ));
        let negative = diagnostic
            .observed_negative
            .as_ref()
            .expect("same existing actual blocked sweep token");
        assert!(negative.assets.current());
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
    fn deployed_goal_topology_reuses_retained_ground_route_and_rejects_wrong_floor() {
        use crate::detour::GoalConnection;
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let c = MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap();
        let pose = WorldPosition {
            map: 0,
            point: Vec3::new(-6487.158, 486.10315, 387.69955),
            orientation: 0.,
        };
        let goal = Vec3::new(-6137.158, 486.10315, 395.60233);
        let route = c.plan_route_cancellable(pose, goal, &|| false).unwrap();
        let on_route = route
            .points()
            .iter()
            .copied()
            .find(|point| point.distance(pose.point) > 3.)
            .unwrap();
        let stacked = Vec3::new(on_route.x, on_route.y, on_route.z + 20.);
        let ranked =
            c.rank_goal_openings(pose, goal, 5., Some(&route), &[stacked, on_route], &|| {
                false
            });
        eprintln!("deployed topology: {ranked:?}");
        assert!(ranked.iter().any(|candidate| candidate.point == stacked
            && candidate.connection == GoalConnection::Unknown));
        assert_eq!(ranked[0].point, on_route);
        assert_eq!(ranked[0].connection, GoalConnection::Connected);
        let cancelled = c.rank_goal_openings(pose, goal, 5., Some(&route), &[on_route], &|| true);
        assert_eq!(cancelled[0].connection, GoalConnection::Unknown);
    }

    #[test]
    #[ignore = "requires local extracted MMAP and VMAP assets"]
    fn deployed_goal_topology_screens_recorded_durnan_and_cave_routes() {
        use crate::detour::GoalConnection;
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let c = MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap();
        // Recorded Durnan exact wall and cave loot-source search origins and goals.
        // This screen reports topology only, not physical passage or arrival.
        for (name, start, facing, goal, range) in [
            (
                "Durnan",
                Vec3::new(-6065.637, 384.2657, 393.59683),
                0.12036134,
                Vec3::new(-6058.379, 385.14322, 393.05124),
                0.6,
            ),
            (
                "Griknir",
                Vec3::new(-6498.2715, 404.83676, 386.06433),
                -1.0510342,
                Vec3::new(-6508.82, 300.758, 370.446),
                18.,
            ),
        ] {
            let pose = WorldPosition {
                map: 0,
                point: start,
                orientation: facing,
            };
            let route = c.plan_route_cancellable(pose, goal, &|| false);
            let Ok(route) = route else {
                eprintln!("{name} no retained route: {:?}", route.err());
                continue;
            };
            let frame = c.sample_local_vision(pose, facing).unwrap();
            let mut openings = frame.verified_opening_candidates();
            let surveyed_count = openings.len();
            // Also report retained route samples as distinct topology controls,
            // not as observed openings or executable steps.
            for point in route.points().iter().copied().filter(|point| {
                let distance = point.distance(start);
                (2. ..=10.).contains(&distance)
            }) {
                if openings.len() == 4 {
                    break;
                }
                if openings.iter().all(|other| other.distance(point) > 1.) {
                    openings.push(point);
                }
            }
            let ranked =
                c.rank_goal_openings(pose, goal, range, Some(&route), &openings, &|| false);
            eprintln!("{name} surveyed_openings={surveyed_count} topology={ranked:?}");
            assert!(
                ranked.iter().all(|candidate| candidate.connection
                    != GoalConnection::ProvenDisconnected
                    || openings[..surveyed_count].contains(&candidate.point)),
                "retained ground-route controls cannot be proven disconnected"
            );
        }
    }

    #[test]
    fn survey_contact_signed_offsets_require_current_physical_evidence() {
        use crate::{terrain::map_tile_path, vmap::GroundAgent};
        let root = std::env::temp_dir().join(format!("wow-survey-contact-{}", std::process::id()));
        std::fs::create_dir_all(root.join("maps")).unwrap();
        std::fs::create_dir_all(root.join("vmaps")).unwrap();
        let map = map_tile_path(&root.join("maps"), 0, -10., -10.).unwrap();
        let model_tile = root.join("vmaps/000_32_32.vmtile");
        let mut tile = vec![0u8; 60];
        tile[..4].copy_from_slice(b"MAPS");
        tile[4..8].copy_from_slice(&9u32.to_le_bytes());
        tile[20..24].copy_from_slice(&44u32.to_le_bytes());
        tile[24..28].copy_from_slice(&16u32.to_le_bytes());
        tile[44..48].copy_from_slice(b"MHGT");
        tile[48..52].copy_from_slice(&1u32.to_le_bytes());
        tile[52..56].copy_from_slice(&10f32.to_le_bytes());
        tile[56..60].copy_from_slice(&10f32.to_le_bytes());
        std::fs::write(&map, &tile).unwrap();
        std::fs::write(&model_tile, b"VMAP_4.8\x00\x00\x00\x00").unwrap();
        std::fs::write(root.join("vmaps/000.vmtree"), b"VMAP_4.8\x01NODE").unwrap();
        let c = MovementController::new(TerrainSampler::new(root.join("maps")).unwrap());
        let origin = WorldPosition {
            map: 0,
            point: Vec3::new(-10., -10., 10.),
            orientation: 0.,
        };
        let agent = GroundAgent {
            radius: 0.3,
            height: 1.6,
            slope_degrees: 45.,
            climb: 0.6,
        };
        let mut proof = VisionAssetEvidence {
            origin_surface: None,
            assets: Default::default(),
        };
        let mut sample = |offset: f32| {
            let mesh = Vec3::new(-9.75, -10., 10. + offset);
            c.survey_ground_contact(
                &mut lock_recover(&c.floors),
                origin,
                mesh,
                mesh,
                agent,
                &mut |used| {
                    assert!(proof.collect(used));
                },
            )
        };
        for signed_offset in [-0.752, 0.752] {
            assert_eq!(sample(signed_offset), Some(10.));
        }
        assert_eq!(
            sample(3.),
            None,
            "an unrelated mesh floor cannot supply a physical endpoint"
        );
        std::fs::remove_file(&model_tile).unwrap();
        assert_eq!(
            sample(0.75),
            None,
            "missing model coverage cannot prove level terrain"
        );
        assert!(proof.assets.contains_key(&map));
        assert!(!proof.current());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "requires WOW_TEST_DATA, recorded Coldridge 420 and Marryk handoffs"]
    fn recorded_near_survey_preserves_strict_departure_directions() {
        use crate::detour::VisionCell;
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let c = lookahead_asset_controller(&root);
        let step = lookahead_asset_controller(&root);
        for (name, feet, facing, goal, first_checked) in [
            (
                "Coldridge 420",
                Vec3::new(-6200.6084, 103.72452, 430.2115),
                1.7228267,
                Vec3::new(-5644.37, -499.163, 396.752),
                0,
            ),
            (
                "Marryk",
                Vec3::new(-6084.565, 384.58487, 395.54224),
                -0.005757672,
                Vec3::new(-6058.379, 385.14322, 393.05124),
                5,
            ),
        ] {
            let origin = WorldPosition {
                map: 0,
                point: feet,
                orientation: facing,
            };
            let (frame, token) = c.sample_independent_local_vision(origin, facing).unwrap();
            assert!(token.unwrap().current());
            assert_eq!(
                frame.origin_support,
                crate::detour::VisionOriginSupport::VerifiedContact
            );
            assert!(
                !frame.planner_opening_candidates_toward(goal).is_empty(),
                "{name}: no candidates"
            );
            for (col, ray) in frame
                .directional_evidence()
                .into_iter()
                .enumerate()
                .skip(first_checked)
            {
                assert_ne!(
                    frame.cells[0][col],
                    VisionCell::UnsafeDrop,
                    "{name} ray {col}"
                );
                assert!(
                    ray.checked_depth_yards >= 0.25,
                    "{name} ray {col} had no checked departure: {ray:?}"
                );
                for r in [0.25, 0.5, 0.695] {
                    let to = Vec3::new(
                        feet.x + r * ray.heading.cos(),
                        feet.y + r * ray.heading.sin(),
                        feet.z,
                    );
                    let route = step.plan_route_cancellable(origin, to, &|| false).unwrap();
                    step.install_route(route, feet);
                    let next = step
                        .next_step_with_3d_arrival(origin, to, 0., LocomotionMode::Ground, true)
                        .unwrap()
                        .unwrap()
                        .next;
                    assert!(step.strictly_clear_ground_step(origin, next));
                    assert!((next.x - to.x).hypot(next.y - to.y) < 0.01);
                }
            }
        }
    }

    #[test]
    #[ignore = "requires local extracted MMAP and VMAP assets"]
    fn dual_vision_uses_bounded_near_static_and_keeps_contention_unknown() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let c = MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap();
        let pose = WorldPosition {
            map: 0,
            point: Vec3::new(-6487.158, 486.10315, 387.69955),
            orientation: 0.,
        };
        let _ = c.sample_local_vision(pose, 0.);
        let observed = c.sample_local_vision(pose, 0.).unwrap();
        let checked = observed
            .static_clearance
            .iter()
            .flatten()
            .filter(|&&cell| cell != StaticClearance::Unknown)
            .count();
        assert!(checked <= crate::detour::VISION_COLLISION_PROBE_LIMIT);
        assert!(
            checked > 0,
            "warm deployed geometry supplies actual static evidence"
        );
        assert!(
            observed.static_clearance[crate::detour::VISION_NEAR_ROWS..]
                .iter()
                .flatten()
                .all(|&cell| cell == StaticClearance::Unknown)
        );
        // The held cache simulates concurrent mandatory foot validation.
        // Advisory sampling cannot wait on it or fabricate clearance.
        let _guard = c.floors.lock().unwrap();
        let contended = c.sample_local_vision(pose, 0.).unwrap();
        assert!(
            contended
                .static_clearance
                .iter()
                .flatten()
                .all(|&cell| cell == StaticClearance::Unknown)
        );
        assert!(contended.ranked_verified_openings().is_empty());
        assert!(contended.ranked_connected_corridors().is_empty());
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
    fn short_recovery_refines_only_observed_clearance_bands() {
        use StaticClearance::*;
        assert!(!short_recovery_refines_band(None, None));
        assert!(!short_recovery_refines_band(Some(Unknown), Some(Blocked)));
        assert!(!short_recovery_refines_band(Some(Clear), Some(Clear)));
        assert!(short_recovery_refines_band(None, Some(Clear)));
        assert!(short_recovery_refines_band(Some(Clear), None));
        assert!(short_recovery_refines_band(Some(Separating), Some(Clear)));
        assert!(short_recovery_refines_band(
            Some(Separating),
            Some(Separating)
        ));
    }

    #[test]
    #[ignore = "requires local extracted MMAP and VMAP assets"]
    fn durnan_narrow_clear_departure_refines_observed_bracket() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let c = MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap()
        .with_maximum_step(0.7);
        let current = WorldPosition {
            map: 0,
            point: Vec3::new(-6156.1387, 382.86722, 395.54242),
            orientation: 0.093,
        };
        let prior = Vec3::new(-6156.72, 382.8129, 395.92636);
        let goal = Vec3::new(-6058.379, 385.14322, 393.05124);
        let heading = (goal.y - current.point.y).atan2(goal.x - current.point.x);
        let incoming = (current.point.x - prior.x, current.point.y - prior.y);
        let reverse = |point| crate::route_reverses_heading(&[current.point, point], incoming);
        let probe = c.isolated_probe(0.7);
        // Neither a blocked coarse endpoint nor blocked finer sample can be
        // admitted. The physically clear but reversing endpoint is likewise
        // vetoed for movement; its actual clearance still bounds the search.
        for deg in [112.5_f32, 123.75] {
            assert!(
                c.short_ground_candidate(
                    &probe,
                    current,
                    heading + deg.to_radians(),
                    0.7,
                    true,
                    &|| false
                )
                .is_none()
            );
        }
        let (_, _, coarse) = c
            .short_ground_candidate(
                &probe,
                current,
                heading + 135_f32.to_radians(),
                0.7,
                true,
                &|| false,
            )
            .expect("actual checked coarse endpoint");
        assert_eq!(
            probe.geometry_snapshot().unwrap()["static_clearance"],
            "clear"
        );
        assert!(reverse(coarse.next));
        let (target, plan) = c
            .ranked_short_recovery(current, heading, &|| false, |_, next| {
                (!reverse(next)).then_some(RecoveryDeparture::Preferred)
            })
            .unwrap()
            .expect("bounded refined clear departure");
        assert!(c.route_snapshot().is_none());
        let actual = c.isolated_probe(0.7);
        actual.install_route(plan, current.point);
        let step = actual
            .next_step(current, target, 0.05, LocomotionMode::Ground)
            .unwrap()
            .expect("first executable checked step");
        assert_eq!(
            actual.geometry_snapshot().unwrap()["static_clearance"],
            "clear"
        );
        assert!(!reverse(step.next));
        assert!(
            step.next.distance(Vec3::new(-6156.549, 383.3439, 395.8407)) < 0.01,
            "actual selected refined contact {:?}",
            step.next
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
        let accepted = WorldPosition {
            orientation: -1.1109774,
            ..current
        };
        assert_eq!(
            controller.local_vision_context_for_survey(accepted, destination, true),
            Some((accepted.orientation, Some(1)))
        );
        assert_eq!(
            controller.local_vision_context_for_survey(accepted, destination, false),
            Some(heading)
        );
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
            controller.local_vision_context_for_survey(accepted, destination, true),
            Some((accepted.orientation, None))
        );
        assert!(
            controller
                .local_vision_context_for_survey(
                    WorldPosition {
                        orientation: f32::NAN,
                        ..accepted
                    },
                    destination,
                    true
                )
                .is_none()
        );
        assert_eq!(
            controller.local_vision_context(current, current.point),
            None
        );
    }

    #[test]
    #[ignore = "requires deployed assets; captured cave ordinary checked turn residue and exact onward"]
    fn recorded_cave_checked_turn_residual_geometry_diagnostic() {
        // Final live run1798369229877-14406 seq92/94: exact intended
        // waypoint, actual accepted short pose and following route points.
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let c = MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap()
        .with_maximum_step(0.7);
        let nav = c.navigation.as_ref().unwrap();
        let actual = WorldPosition {
            map: 0,
            point: Vec3::new(-6526.407, 468.64838, 388.54584),
            orientation: -2.7247498,
        };
        let intended = Vec3::new(-6526.4575, 468.62607, 388.54294);
        let bad = Vec3::new(-6526.9062, 468.18518, 388.6054);
        let onward = Vec3::new(-6526.9336, 468.15997, 388.609);
        let end = Vec3::new(-6527.313, 467.5764, 388.5492);
        let step = |from: WorldPosition, to: Vec3| MovementStep {
            next: to,
            ground_heights: None,
            remaining: from.point.distance(to),
            remaining_basis: RouteDistanceBasis::ThreeD,
            remaining_target: to,
        };
        let probe = c.isolated_probe(0.7);
        assert_eq!(
            probe.validate_local_geometry(nav, actual, step(actual, bad)),
            Err(NavigationError::LocalGeometryBlocked)
        );
        eprintln!("CAVE TURN DIRECT FAIL {:?}", probe.geometry_snapshot());
        assert!(checked_ground_waypoint_reached(actual.point, intended));
        assert!(!checked_horizon_contact_matches(actual.point, intended));
        let mut here = actual;
        for next in [intended, onward, end] {
            let result = probe.validate_local_geometry(nav, here, step(here, next));
            eprintln!(
                "CAVE TURN EXACT {:?}->{next:?} result={result:?} geometry={:?}",
                here.point,
                probe.geometry_snapshot()
            );
            assert!(result.is_ok());
            assert!(probe.strictly_clear_ground_step(here, next));
            here.point = next;
        }
        // Reconstruct the exact deployed checked suffix from seq91/92/94.
        // This is fixture-only captured geometry, not an introduced route.
        let prior = Vec3::new(-6525.82, 468.90854, 388.58023);
        let goal = Vec3::new(-6508.82, 300.758, 370.446);
        let points = vec![prior, intended, onward, end];
        let surfaces = nav.route_surfaces(
            0,
            &points.iter().map(|p| [p.x, p.y, p.z]).collect::<Vec<_>>(),
        );
        let mut plan = planned_route(0, goal, points, surfaces).unwrap();
        plan.replan_at_end = true;
        plan.connector_prefix_len = 4;
        c.install_checked_horizon_route(plan.clone(), actual.point);
        let contact = c
            .checked_horizon_proactive_turn_contact(actual, goal)
            .expect("precision contact prevents original support hole");
        let positive = c
            .next_step_with_3d_arrival(actual, goal, 18., LocomotionMode::Ground, true)
            .unwrap()
            .unwrap();
        assert_eq!(positive.next, intended);
        assert!(c.strictly_clear_ground_step(actual, positive.next));
        assert!(c.checked_horizon_turn_contact_matches(
            WorldPosition {
                point: intended,
                ..actual
            },
            goal,
            contact,
            intended
        ));
        // Preserve the post-skip recovery regression as a distinct state:
        // reproduce the old already-advanced cursor from the capture.
        c.install_checked_horizon_route(plan.clone(), actual.point);
        lock_recover(&c.route).as_mut().unwrap().index = 2;
        let revision = c.installed_route_revision().unwrap();
        let fail = || {
            assert_eq!(
                c.validate_local_geometry(nav, actual, step(actual, bad)),
                Err(NavigationError::LocalGeometryBlocked)
            );
        };
        fail();
        assert!(
            c.checked_horizon_turn_residual_after_failure(actual, goal, 0.01, &mut 0, |_, _| true)
                .is_none()
        );
        assert!(
            c.checked_horizon_turn_residual_after_failure(actual, goal, 0.7, &mut 1, |_, _| true)
                .is_none()
        );
        let mut rejected = 0;
        assert!(
            c.checked_horizon_turn_residual_after_failure(
                actual,
                goal,
                0.7,
                &mut rejected,
                |_, _| false
            )
            .is_none()
        );
        assert_eq!(rejected, 1, "reserve even rejected proof");
        assert!(
            c.checked_horizon_turn_residual_after_failure(
                actual,
                goal,
                0.7,
                &mut rejected,
                |_, _| true
            )
            .is_none()
        );
        let (turn, residual) = c
            .checked_horizon_turn_residual_after_failure(actual, goal, 0.6849138, &mut 0, |_, _| {
                true
            })
            .expect("exact skipped checked corner recovery");
        assert_eq!(turn.revision, revision);
        assert_eq!(turn.index, 1);
        assert_eq!(residual.next, intended);
        assert_eq!(turn.onward, onward);
        assert!(c.strictly_clear_ground_step(actual, residual.next));
        assert_eq!(c.route_snapshot().unwrap()["index"], 2);
        let reached = WorldPosition {
            point: intended,
            ..actual
        };
        assert!(c.checked_horizon_turn_contact_matches(reached, goal, turn, turn.contact));
        assert!(!c.checked_horizon_turn_contact_matches(actual, goal, turn, turn.contact));
        assert!(!c.local_connector_end_reached(reached, goal));
        let next = c
            .next_step_with_3d_arrival(reached, goal, 18., LocomotionMode::Ground, true)
            .unwrap()
            .unwrap();
        assert!(c.strictly_clear_ground_step(reached, next.next));
        assert_eq!(next.next, onward);
        let mut missing = plan.clone();
        missing.surfaces[1] = None;
        c.install_checked_horizon_route(missing, actual.point);
        fail();
        assert!(
            c.checked_horizon_turn_residual_after_failure(actual, goal, 0.7, &mut 0, |_, _| true)
                .is_none()
        );
        c.install_route(plan, actual.point);
        fail();
        assert!(
            c.checked_horizon_turn_residual_after_failure(actual, goal, 0.7, &mut 0, |_, _| true)
                .is_none()
        );
        assert!(!c.checked_horizon_turn_contact_matches(reached, goal, turn, turn.contact));
    }

    #[test]
    #[ignore = "requires deployed assets; exact recorded stationary zero-positive block"]
    fn recorded_stationary_blocked_departure_has_strict_nonreturning_onward() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let c = lookahead_asset_controller(&root);
        let origin = WorldPosition {
            map: 0,
            point: Vec3::new(-6064.007, 383.42892, 392.76285),
            orientation: 2.8991518,
        };
        for (goal, range) in [
            (Vec3::new(-6208.34, 605.062, 393.214), 18.),
            (Vec3::new(-6222.47, 688.973, 385.002), 3.75),
        ] {
            let request = GroundStaticJoinRequest {
                context: GroundPreviewContext {
                    stamp: ValidityStamp::default(),
                    character: 3189,
                },
                current: origin,
                destination: goal,
                maximum_step: 0.7,
                acceptable_range: range,
                use_3d_arrival: true,
            };
            let raw = c.plan_route_cancellable(origin, goal, &|| false).unwrap();
            let (failure, blocked) =
                c.preview_ground_bypass_candidate(&raw, request, false, &|| false);
            assert_eq!(failure.unwrap_err().measurement.unwrap().checked_steps, 0);
            let blocked = blocked.expect("exact retained static obstruction");
            assert!(
                c.isolated_probe(0.7)
                    .plan_blocked_departure(
                        &blocked,
                        &|| false,
                        |_| panic!("wrong scope"),
                        |_| panic!("wrong scope completion"),
                        |_, _| true,
                        |_, _| None
                    )
                    .is_none()
            );
            assert!(
                c.plan_blocked_departure(
                    &blocked,
                    &|| true,
                    |_| panic!("cancelled"),
                    |_| panic!("cancelled completion"),
                    |_, _| true,
                    |_, _| None
                )
                .is_none()
            );
            assert!(
                c.plan_blocked_departure(
                    &blocked,
                    &|| false,
                    |_| false,
                    |_| panic!("unreserved completion"),
                    |_, _| panic!("unreserved"),
                    |_, _| None
                )
                .is_none()
            );
            // Cancellation after a current witness is accepted is incomplete,
            // not a completed negative observation.
            let cancelled = std::sync::atomic::AtomicBool::new(false);
            assert!(
                c.plan_blocked_departure(
                    &blocked,
                    &|| cancelled.load(std::sync::atomic::Ordering::Relaxed),
                    |_| {
                        cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
                        true
                    },
                    |_| panic!("incomplete search must not publish a memo"),
                    |_, _| panic!("cancelled before candidate proof"),
                    |_, _| None,
                )
                .is_none()
            );
            // Exercise the fully evaluated negative result separately from a
            // selected positive result. This rejection models a admission
            // callback which supplies no useful checked continuation.
            let negative = std::cell::RefCell::new(None);
            let one_leg_seen = std::cell::Cell::new(false);
            assert!(
                c.plan_blocked_departure(
                    &blocked,
                    &|| false,
                    |_| true,
                    |witness| *negative.borrow_mut() = Some(witness),
                    |from, _| from.point == origin.point,
                    |first, _| {
                        assert_eq!(first.segment.points().len(), 2);
                        one_leg_seen.set(true);
                        None
                    },
                )
                .is_none()
            );
            assert!(
                one_leg_seen.get(),
                "one positively proved leg is evaluated, not discarded for length"
            );
            let negative = negative
                .into_inner()
                .expect("all finite candidate directions evaluated");
            assert_eq!(
                negative.completion(),
                Some(GroundDepartureCompletion::Exhausted)
            );
            assert!(negative.same_obstruction(&negative));
            let mut different_goal = negative.clone();
            different_goal.destination.x += 1.;
            assert!(
                !negative.same_obstruction(&different_goal),
                "onward exhaustion depends on the goal"
            );
            let reserved = std::cell::Cell::new(false);
            let completed = std::cell::RefCell::new(None);
            let first=c.plan_blocked_departure(&blocked,&||false,|witness| { assert!(witness.current(request.context,origin)); !reserved.replace(true) },|witness| { assert_eq!(witness.completion(), Some(GroundDepartureCompletion::Selected)); *completed.borrow_mut() = Some(witness); },|_,_|true,|first,stopped|{
                let next_request=GroundStaticJoinRequest{current:first.endpoint,..request};
                let proof=std::cell::RefCell::new(None);
                let raw=c.plan_progress_connector(next_request,stopped,|_,_|true,|plan|{
                    let Some(next)=c.checked_ground_horizon(plan,next_request,stopped,|_,_|true) else {return false;};
                    let previous=first.segment.points();
                    let gap=next.segment.points().iter().skip(1).map(|point|previous[..previous.len()-1].iter().map(|old|point.distance(*old)).fold(f32::INFINITY,f32::min)).fold(f32::INFINITY,f32::min);
                    let gain=first.endpoint.point.distance(goal)-next.endpoint.point.distance(goal);
                    eprintln!("TURNING DEPARTURE origin={origin:?} goal={goal:?} first={:?} onward={:?} gap={gap} gain={gain}",first.segment.points(),next.segment.points());
                    if gap>=0.6 && gain>=1.5 {
                        *proof.borrow_mut()=Some(next);
                        true
                    } else {false}
                });
                raw.and_then(|_| proof.into_inner())
            }).expect("naturally generated strict departure and useful onward");
            assert!(reserved.get());
            assert_eq!(first.segment.points().first(), Some(&origin.point));
            assert!(first.segment.requires_replan_at_end() && first.segment.targets(goal));
            assert!(first.continuation_hint.is_none());
            let second = first.prepared.as_deref().unwrap();
            assert!(second.segment.targets(goal) && second.segment.requires_replan_at_end());
            assert_eq!(second.segment.points().first(), Some(&first.endpoint.point));
            assert!(first.endpoint.point.distance(goal) > origin.point.distance(goal));
            for proof in [&first, second] {
                let arc: f32 = proof
                    .segment
                    .points()
                    .windows(2)
                    .map(|w| w[0].distance(w[1]))
                    .sum();
                assert!(arc > 0. && arc <= 10.);
                let mut pose = WorldPosition {
                    point: proof.segment.points()[0],
                    ..origin
                };
                let probe = c.isolated_probe(0.7);
                probe.install_checked_horizon_route(proof.segment.clone(), pose.point);
                for point in proof.segment.points().iter().skip(1) {
                    let step = probe
                        .next_step_with_3d_arrival(pose, goal, range, LocomotionMode::Ground, true)
                        .unwrap()
                        .unwrap();
                    assert_eq!(step.next, *point);
                    assert!(probe.strictly_clear_ground_step(pose, step.next));
                    pose.point = step.next;
                }
            }
            assert!(
                c.plan_blocked_departure(
                    &blocked,
                    &|| false,
                    |witness| {
                        assert!(witness.current(request.context, origin));
                        !completed
                            .borrow()
                            .as_ref()
                            .unwrap()
                            .same_obstruction(witness)
                    },
                    |_| panic!("repeat completion"),
                    |_, _| panic!("repeat"),
                    |_, _| None
                )
                .is_none()
            );
        }
    }

    #[test]
    #[ignore = "requires deployed assets; exact deep cave grade failure diagnostic"]
    fn recorded_deep_cave_checked_turn_grade_diagnostic() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let c = lookahead_asset_controller(&root);
        let nav = c.navigation.as_ref().unwrap();
        let actual = WorldPosition {
            map: 0,
            point: Vec3::new(-6472.6934, 350.9532, 378.15063),
            orientation: -2.536_265,
        };
        let prior = Vec3::new(-6472.1753, 351.26477, 378.1986);
        let intended = Vec3::new(-6472.769, 350.9008, 378.14307);
        let bad = Vec3::new(-6472.869, 350.27634, 378.13223);
        let onward = Vec3::new(-6472.8857, 350.21228, 378.1254);
        let end = Vec3::new(-6472.996, 349.5258, 378.05838);
        let goal = Vec3::new(-6508.82, 300.758, 370.446);
        let old_pass = Vec3::new(-6472.7476, 350.91476, 378.1452);
        let xyz = |p: Vec3| [p.x, p.y, p.z];
        let step = |from: WorldPosition, to: Vec3| MovementStep {
            next: to,
            ground_heights: None,
            remaining: from.point.distance(to),
            remaining_basis: RouteDistanceBasis::ThreeD,
            remaining_target: to,
        };
        let surfaces = nav.route_surfaces(0, &[xyz(prior), xyz(intended), xyz(onward), xyz(end)]);
        eprintln!("DEEP CAVE ROUTE SURFACES {surfaces:?}");
        let agent = nav
            .ground_agent(0, &[xyz(actual.point), xyz(intended), xyz(onward)])
            .unwrap();
        for point in [prior, actual.point, intended, old_pass, onward] {
            let pose = WorldPosition { point, ..actual };
            eprintln!(
                "DEEP CAVE CONTACT {point:?} nearest={:?} physical={:?} own={:?}",
                nav.route_surfaces(0, &[xyz(point)]),
                c.resolve_ground_z(pose, GroundZMode::PhysicalSupport(agent), &|| false),
                surfaces
                    .iter()
                    .flatten()
                    .map(|&surface| nav.exact_own_ground_surface_current(surface, xyz(point)))
                    .collect::<Vec<_>>(),
            );
        }
        let probe = c.isolated_probe(0.7);
        let direct = probe.validate_local_geometry(nav, actual, step(actual, bad));
        eprintln!(
            "DEEP CAVE DIRECT {direct:?} {:?}",
            probe.geometry_snapshot()
        );
        assert_eq!(direct, Err(NavigationError::FloorDiscontinuity));
        assert!(checked_ground_waypoint_reached(actual.point, intended));
        assert!(!checked_horizon_contact_matches(actual.point, intended));
        for (from, to) in [
            (actual.point, intended),
            (intended, onward),
            (old_pass, onward),
            (intended, end),
        ] {
            let pose = WorldPosition {
                point: from,
                ..actual
            };
            let result = probe.validate_local_geometry(nav, pose, step(pose, to));
            if result.is_ok() {
                let guard = lock_recover(&probe.geometry);
                let evidence = guard.as_ref().unwrap();
                let points = evidence.probes.as_ref().unwrap();
                let exact = evidence
                    .sample
                    .as_ref()
                    .unwrap()
                    .exact_surfaces
                    .iter()
                    .copied()
                    .collect::<Option<Vec<_>>>()
                    .unwrap();
                eprintln!(
                    "DEEP CAVE EXACT CHAIN {from:?}->{to:?} valid={} evidence={exact:?}",
                    nav.exact_ground_support_current(0, points, &exact, &|| false)
                );
            }
            eprintln!(
                "DEEP CAVE LEG {from:?}->{to:?} result={result:?} strict={} geometry={:?}",
                probe.strictly_clear_ground_step(pose, to),
                probe.geometry_snapshot()
            );
        }
        // Actual preceding accepted prediction (seq529), rather than the
        // planned prior contact. Inspect exact live support alternatives.
        let before = WorldPosition {
            point: Vec3::new(-6_472.115, 351.35324, 378.20316),
            ..actual
        };
        let before_result = probe.validate_local_geometry(nav, before, step(before, actual.point));
        eprintln!(
            "DEEP CAVE PRECEDING {before_result:?} {:?}",
            probe.geometry_snapshot()
        );
        let old_contact = probe.observed_step_support_surface(actual).unwrap();
        let prior_surface = surfaces[0].unwrap();
        let onward_surface = surfaces[2].unwrap();
        eprintln!(
            "DEEP CAVE ADJACENCY old={:?} new={:?}",
            nav.adjacent_ground_surfaces(
                0,
                [xyz(before.point), xyz(actual.point)],
                [prior_surface.identity, old_contact.identity]
            ),
            nav.adjacent_ground_surfaces(
                0,
                [xyz(intended), xyz(onward)],
                [old_contact.identity, onward_surface.identity]
            )
        );
        for point in [
            before.point,
            actual.point,
            Vec3::new(
                (actual.point.x + intended.x) * 0.5,
                (actual.point.y + intended.y) * 0.5,
                (actual.point.z + intended.z) * 0.5,
            ),
            intended,
            onward,
        ] {
            let observation = nav
                .surface_candidates(
                    0,
                    &[SurfaceProbe {
                        point: xyz(point),
                        raw_terrain_height: None,
                        route_height: None,
                        previous: None,
                    }],
                )
                .remove(0);
            let physics =
                lock_recover(&c.floors).verified_support_height(&c.vmaps_dir, 0, point, agent);
            eprintln!(
                "DEEP CAVE OWN CHAIN point={point:?} physical={physics:?} complete={} alternatives={:?}",
                !observation.truncated, observation.candidates
            );
            for candidate in observation.candidates {
                let surface = RouteSurface {
                    identity: candidate.identity,
                    height: candidate.height,
                    flags: candidate.flags,
                    kind: candidate.kind,
                    area: candidate.area,
                    ..old_contact
                };
                if let Some(own) = nav.exact_own_ground_surface_current(surface, xyz(point)) {
                    eprintln!(
                        "DEEP CAVE OWN ALTERNATIVE point={point:?} own={own:?} reciprocal={:?} same_height={}",
                        nav.adjacent_ground_surfaces(
                            0,
                            [xyz(point), xyz(point)],
                            [old_contact.identity, own.identity]
                        ),
                        crate::vmap::FloorCache::contact_matches_pose(
                            own.height,
                            Vec3::new(
                                point.x,
                                point.y,
                                nav.exact_own_ground_surface_current(old_contact, xyz(point))
                                    .map_or(f32::NAN, |s| s.height)
                            )
                        )
                    );
                }
            }
        }
        // All fifteen exact installed route27 contacts from seq522–531.
        let full = vec![
            Vec3::new(-6469.835, 354.74033, 378.11646),
            Vec3::new(-6470.2207, 354.1563, 378.1181),
            Vec3::new(-6470.609, 353.5762, 378.14935),
            Vec3::new(-6470.999, 352.99768, 378.18036),
            Vec3::new(-6471.391, 352.42017, 378.21124),
            Vec3::new(-6471.783, 351.84225, 378.22858),
            prior,
            intended,
            onward,
            end,
            Vec3::new(-6473.105, 348.83896, 377.99146),
            Vec3::new(-6473.21, 348.15152, 377.92487),
            Vec3::new(-6473.305, 347.4626, 377.85904),
            Vec3::new(-6473.3896, 346.7722, 377.79413),
            Vec3::new(-6473.4736, 346.0872, 377.68686),
        ];
        let source = planned_route(
            0,
            goal,
            full.clone(),
            nav.route_surfaces(0, &full.iter().copied().map(xyz).collect::<Vec<_>>()),
        )
        .unwrap();
        let start = WorldPosition {
            point: full[0],
            orientation: -2.1534052,
            ..actual
        };
        let legs = full
            .windows(2)
            .map(|pair| {
                (
                    WorldPosition {
                        point: pair[0],
                        ..start
                    },
                    pair[1],
                )
            })
            .collect::<Vec<_>>();
        let rebuilt = c
            .checked_connector_segments(start, goal, legs.clone(), &source, &|| false)
            .unwrap();
        eprintln!(
            "DEEP CAVE FULL METADATA {:?} {:?}",
            rebuilt.surfaces[7], rebuilt.surfaces[8]
        );
        for (from, to) in &legs {
            let result = probe.validate_local_geometry(nav, *from, step(*from, *to));
            eprintln!(
                "DEEP CAVE FULL LEG {:?}->{to:?} result={result:?} exact={:?}",
                from.point,
                probe.observed_step_support_surface(WorldPosition {
                    point: *to,
                    ..*from
                })
            );
        }
        eprintln!(
            "DEEP CAVE FULL OWN {:?} {:?} {:?}",
            nav.exact_own_ground_surface_current(rebuilt.surfaces[7].unwrap(), xyz(actual.point)),
            nav.exact_own_ground_surface_current(rebuilt.surfaces[7].unwrap(), xyz(intended)),
            nav.exact_own_ground_surface_current(rebuilt.surfaces[8].unwrap(), xyz(onward))
        );
        let mut plan = rebuilt;
        plan.replan_at_end = true;
        plan.connector_prefix_len = plan.points.len();
        // The production cursor holds this exact intermediate contact.
        // No route replacement, cursor rewind, or alternate surface.
        let exact = c.isolated_probe(0.7009684);
        exact.install_checked_horizon_route(plan.clone(), start.point);
        for point in &full[..7] {
            exact
                .next_step_with_3d_arrival(
                    WorldPosition {
                        point: *point,
                        ..actual
                    },
                    goal,
                    18.,
                    LocomotionMode::Ground,
                    true,
                )
                .unwrap();
        }
        {
            let guard = lock_recover(&exact.route);
            let cursor = guard.as_ref().unwrap();
            assert_eq!(cursor.index, 7);
            assert_eq!(
                cursor.connector_end_policy,
                ConnectorEndPolicy::CheckedEndpoint
            );
            assert_ne!(
                cursor.surfaces[7].unwrap().identity,
                cursor.surfaces[8].unwrap().identity
            );
            assert!(checked_ground_waypoint_reached(
                actual.point,
                cursor.points[7]
            ));
            assert!(!checked_horizon_contact_matches(
                actual.point,
                cursor.points[7]
            ));
        }
        // A nearby position outside the incoming forward half-space or
        // purely vertical correction never authorizes a residual.
        let past = WorldPosition {
            point: Vec3::new(intended.x - 0.03, intended.y - 0.02, intended.z),
            ..actual
        };
        let vertical = WorldPosition {
            point: Vec3::new(intended.x, intended.y, intended.z + 0.05),
            ..actual
        };
        for invalid in [past, vertical] {
            assert!(exact.checked_horizon_endpoint_needs_replan(invalid, goal));
            assert!(
                exact
                    .checked_horizon_proactive_turn_contact(invalid, goal)
                    .is_none()
            );
        }
        // Same-surface metadata is not a precision trigger.
        let mut same = lock_recover(&exact.route).as_ref().unwrap().clone();
        same.surfaces[8] = same.surfaces[7];
        assert!(!same.exact_intermediate_contact_required());
        let contact = exact
            .checked_horizon_proactive_turn_contact(actual, goal)
            .unwrap();
        let short = exact
            .clone()
            .with_maximum_step(0.05)
            .next_step_with_3d_arrival(actual, goal, 18., LocomotionMode::Ground, true)
            .unwrap()
            .unwrap();
        assert!(exact.strictly_clear_ground_step(actual, short.next));
        assert!(actual.point.distance(short.next) <= 0.05);
        assert!(!checked_horizon_contact_matches(short.next, intended));
        assert_eq!(exact.route_snapshot().unwrap()["index"], 7);
        assert!(!exact.checked_horizon_turn_contact_matches(
            WorldPosition {
                point: intended,
                ..actual
            },
            goal,
            contact,
            intended
        ));
        assert_eq!(contact.index, 7);
        assert!(contact.pre_advance);
        // The proof is keyed to the exact sent point, not a rounded
        // intended waypoint, when normal grounding ends within .01.
        let shifted = Vec3::new(intended.x + 0.004, intended.y, intended.z);
        assert_ne!(shifted, intended);
        assert!(checked_horizon_contact_matches(shifted, intended));
        exact
            .validate_local_geometry(nav, actual, step(actual, shifted))
            .unwrap();
        let shifted_pose = WorldPosition {
            point: shifted,
            ..actual
        };
        assert!(exact.checked_horizon_turn_contact_matches(shifted_pose, goal, contact, shifted));
        assert!(!exact.checked_horizon_turn_contact_matches(shifted_pose, goal, contact, intended));

        let residual = exact
            .next_step_with_3d_arrival(actual, goal, 18., LocomotionMode::Ground, true)
            .unwrap()
            .unwrap();
        eprintln!(
            "DEEP CAVE PROACTIVE normal residual={residual:?} geometry={:?}",
            exact.geometry_snapshot()
        );
        assert_eq!(residual.next, intended);
        assert!(exact.strictly_clear_ground_step(actual, residual.next));
        assert_eq!(exact.route_snapshot().unwrap()["index"], 7);
        let accepted = WorldPosition {
            point: residual.next,
            ..actual
        };
        assert!(exact.checked_horizon_turn_contact_matches(accepted, goal, contact, residual.next));
        assert!(!exact.checked_horizon_turn_contact_matches(actual, goal, contact, residual.next));
        let mut stale = contact;
        stale.revision += 1;
        assert!(!exact.checked_horizon_turn_contact_matches(accepted, goal, stale, residual.next));
        let next = exact
            .next_step_with_3d_arrival(accepted, goal, 18., LocomotionMode::Ground, true)
            .unwrap()
            .unwrap();
        eprintln!(
            "DEEP CAVE PROACTIVE actual accepted contact onward={next:?} geometry={:?}",
            exact.geometry_snapshot()
        );
        assert_eq!(next.next, onward);
        assert!(exact.strictly_clear_ground_step(accepted, next.next));
        assert_eq!(exact.route_snapshot().unwrap()["index"], 8);
        c.install_route(plan, start.point);
        for point in &full[..7] {
            let _ = c
                .next_step_with_3d_arrival(
                    WorldPosition {
                        point: *point,
                        ..actual
                    },
                    goal,
                    18.,
                    LocomotionMode::Ground,
                    true,
                )
                .unwrap();
        }
        let result = c.next_step_with_3d_arrival(actual, goal, 18., LocomotionMode::Ground, true);
        eprintln!(
            "DEEP CAVE INSTALLED {result:?} route={:?} geometry={:?}",
            c.route_snapshot(),
            c.geometry_snapshot()
        );
        assert_eq!(result.unwrap_err(), NavigationError::FloorDiscontinuity);
    }

    #[test]
    #[ignore = "requires deployed assets; exact recorded ordinary horizon residuals"]
    fn recorded_checked_horizon_endpoint_consumes_both_residuals_without_legacy_range_change() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let c = lookahead_asset_controller(&root);
        let nav = c.navigation.as_ref().unwrap();
        let goal = Vec3::new(-6222.47, 688.973, 385.002);
        let endpoint = Vec3::new(-6073.201, 385.77606, 393.59787);
        for point in [
            Vec3::new(-6073.116, 385.7645, 393.5977),
            Vec3::new(-6073.0913, 385.7611, 393.59763),
        ] {
            let origin = WorldPosition {
                map: 0,
                point,
                orientation: -2.30607,
            };
            let surfaces = nav.route_surfaces(
                0,
                &[
                    [point.x, point.y, point.z],
                    [endpoint.x, endpoint.y, endpoint.z],
                ],
            );
            let mut plan = planned_route(0, goal, vec![point, endpoint], surfaces).unwrap();
            plan.replan_at_end = true;
            plan.connector_prefix_len = 2;
            // The very same physical source retains legacy approximate endpoint semantics.
            c.install_route(plan.clone(), point);
            assert!(c.local_connector_end_reached(origin, goal));
            c.install_checked_horizon_route(plan.clone(), point);
            assert!(c.route_is_ready(origin, goal));
            assert!(!c.local_connector_end_reached(origin, goal));
            assert_eq!(
                c.checked_horizon_endpoint_residual(origin, goal),
                Some(endpoint)
            );
            let step = c
                .next_step_with_3d_arrival(origin, goal, 5., LocomotionMode::Ground, true)
                .unwrap()
                .unwrap();
            assert_eq!(step.next, endpoint);
            assert!(c.strictly_clear_ground_step(origin, step.next));
            let reached = WorldPosition {
                point: step.next,
                ..origin
            };
            assert!(c.local_connector_end_reached(reached, goal));
            assert!(!c.route_is_ready(reached, goal));
            assert_eq!(
                c.next_step_with_3d_arrival(reached, goal, 5., LocomotionMode::Ground, true),
                Err(NavigationError::RouteCursorMissing)
            );
            // Same XY, wrong floor cannot cause vertical-only movement or seam credit.
            let wrong = WorldPosition {
                point: Vec3 {
                    z: endpoint.z + 0.5,
                    ..endpoint
                },
                ..origin
            };
            assert!(!c.local_connector_end_reached(wrong, goal));
            assert!(!c.route_is_ready(wrong, goal));
            assert_eq!(
                c.next_step_with_3d_arrival(wrong, goal, 5., LocomotionMode::Ground, true),
                Err(NavigationError::RouteCursorMissing)
            );
            let past = WorldPosition {
                point: Vec3::new(
                    endpoint.x + (endpoint.x - point.x) * 0.5,
                    endpoint.y + (endpoint.y - point.y) * 0.5,
                    endpoint.z,
                ),
                ..origin
            };
            assert!(c.checked_horizon_endpoint_needs_replan(past, goal));
            assert!(!c.local_connector_end_reached(past, goal));
            assert!(c.checked_horizon_endpoint_residual(past, goal).is_none());
            assert!(!c.route_is_ready(past, goal));
            // Reached exact endpoint yields the actual static witness and a strict onward strip.
            let base = c.plan_route_cancellable(reached, goal, &|| false).unwrap();
            let request = GroundStaticJoinRequest {
                context: GroundPreviewContext {
                    stamp: ValidityStamp::default(),
                    character: 1,
                },
                current: reached,
                destination: goal,
                maximum_step: 0.7,
                acceptable_range: 5.,
                use_3d_arrival: true,
            };
            let (_, witness) = c.preview_ground_bypass_candidate(&base, request, false, &|| false);
            let candidate = c
                .plan_local_bypass(
                    &witness.expect("exact contact static witness"),
                    &|| false,
                    |_, _| true,
                    |_| true,
                )
                .unwrap()
                .expect("existing checked bypass");
            let onward = c
                .checked_ground_horizon(&candidate.plan, request, &|| false, |_, _| true)
                .expect("positive onward strip");
            assert!(onward.endpoint.point.distance(reached.point) > 5.);
        }
    }

    #[test]
    #[ignore = "requires WOW_TEST_DATA extracted terrain, MMAP and VMAP"]
    fn recorded_2160_cursor_stitch_proves_short_pair_before_tiny_residual() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        // Revision 23 of the earlier Coldridge replay. These are recorded
        // checked route targets, not a new source of movement authority.
        let points = vec![
            Vec3::new(-6104.168, 52.775337, 413.55093),
            Vec3::new(-6103.705, 52.25033, 413.55374),
            Vec3::new(-6103.245, 51.728893, 413.4853),
            Vec3::new(-6102.7856, 51.20759, 413.41473),
            Vec3::new(-6102.349, 50.712723, 413.3479),
            Vec3::new(-6101.6655, 50.58876, 413.41895),
            Vec3::new(-6100.982, 50.4648, 413.48996),
            Vec3::new(-6100.303, 50.341812, 413.5986),
            Vec3::new(-6099.63, 50.21973, 413.7397),
            Vec3::new(-6098.9434, 50.095234, 413.70782),
            Vec3::new(-6098.257, 49.97077, 413.67603),
            Vec3::new(-6097.5703, 49.84631, 413.64423),
            Vec3::new(-6096.884, 49.721844, 413.61243),
            Vec3::new(-6096.198, 49.597595, 413.66455),
            Vec3::new(-6095.5127, 49.473278, 413.71255),
        ];
        let start = WorldPosition {
            map: 0,
            point: points[0],
            orientation: -0.84825754,
        };
        let goal = Vec3::new(-5590.81, -523.344, 399.735);
        let seam = WorldPosition {
            point: *points.last().unwrap(),
            ..start
        };
        let request = GroundStaticJoinRequest {
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
            current: start,
            destination: goal,
            maximum_step: 0.7,
            acceptable_range: 3.75,
            use_3d_arrival: true,
        };
        for budget in [0.70609146_f32, 0.698_022_8] {
            let c = lookahead_asset_controller(&root);
            let xyz: Vec<_> = points.iter().map(|p| [p.x, p.y, p.z]).collect();
            let surfaces = c.navigation.as_ref().unwrap().route_surfaces(0, &xyz);
            let mut hint = planned_route(0, goal, points.clone(), surfaces).unwrap();
            hint.replan_at_end = true;
            hint.connector_prefix_len = points.len();
            // Reconstruct the exact strip only through normal independent
            // proof. Reject a fixture that cannot reproduce the recorded
            // route and do not fabricate a checked install token.
            let mut d = GroundHorizonDiagnostic::default();
            let proof = c
                .checked_ground_horizon_observed(&hint, request, &|| false, |_, _| true, &mut d)
                .unwrap_or_else(|| panic!("recorded strip reconstruction failed: {d:?}"));
            assert_eq!(
                proof.segment.points(),
                points.as_slice(),
                "must reproduce recorded strip"
            );
            let token = proof.checked_install_proof().unwrap();
            c.install_checked_horizon_route_with_proof(proof.segment, start.point, Some(token));
            let revision = c.installed_route_revision().unwrap();
            let c = c.with_maximum_step(budget);
            let first = c
                .next_step_with_3d_arrival(start, goal, 3.75, LocomotionMode::Ground, true)
                .unwrap()
                .unwrap();
            assert!(c.strictly_clear_ground_step(start, first.next));
            assert!(first.next.distance(start.point) <= budget + 0.0001);
            let current = WorldPosition {
                point: first.next,
                ..start
            };
            eprintln!(
                "budget={budget} current={current:?} expected={:?} exact_index={:?} support={:?}",
                points[1],
                points.iter().position(|p| *p == current.point),
                c.observed_step_support_surface(current)
            );
            if budget > 0.7 {
                assert_eq!(first.next, points[1]);
                continue;
            }
            assert_eq!(
                first.next,
                Vec3::new(-6103.7065, 52.251762, 413.5537),
                "reconstructed partial receipt"
            );
            assert!(!points.contains(&current.point));
            let seam_request = GroundStaticJoinRequest {
                current: seam,
                ..request
            };
            let snapshot = c
                .capture_ground_cursor_stitch(current, revision, seam_request)
                .expect("current positive ground support and retained exact suffix");
            assert_eq!(snapshot.index, 2);
            let contact = points[2];
            let navigation = c.navigation.as_ref().unwrap();
            let target = RouteStepTarget {
                waypoint: contact,
                index: snapshot.index,
                final_waypoint: false,
            };
            let make = |cap| {
                let mut probe = c.isolated_probe(cap);
                probe.capture_exact_assets = true;
                *lock_recover(&probe.route) = Some(snapshot.route.clone());
                probe
            };
            let step = |probe: &MovementController, pose: WorldPosition| {
                probe
                    .checked_routed_ground_step(navigation, pose, target, 0., true)
                    .ok()
                    .flatten()
            };
            let ordinary = make(0.7);
            let clipped = step(&ordinary, current).unwrap();
            assert!(ordinary.strictly_clear_ground_step(current, clipped.next));
            let here = WorldPosition {
                point: clipped.next,
                ..current
            };
            assert!(here.point.distance(contact) < ROUTED_WAYPOINT_CONTACT_EPSILON);
            assert_eq!(
                ordinary.validate_local_geometry(
                    navigation,
                    here,
                    MovementStep {
                        next: contact,
                        ground_heights: None,
                        remaining: here.point.distance(contact),
                        remaining_basis: RouteDistanceBasis::ThreeD,
                        remaining_target: contact,
                    }
                ),
                Err(NavigationError::FloorDiscontinuity)
            );
            assert!(!ordinary.strictly_clear_ground_step(here, contact));
            let token = snapshot.route.checked_install_proof.as_ref().unwrap();
            assert!(
                MovementController::prove_short_contact_pair(
                    GroundStaticJoinRequest {
                        current,
                        maximum_step: 0.05,
                        ..request
                    },
                    contact,
                    0.25,
                    &token.assets,
                    &make,
                    &step,
                )
                .is_none(),
                "insufficient budget must not prove contact"
            );
            let stitch = c
                .prove_ground_cursor_stitch(snapshot.clone(), &|| false, |_, _| true)
                .expect("independently prove the actual partial receipt's shorter contact pair");
            assert_eq!(stitch.points()[0], current.point);
            assert_eq!(stitch.points()[2], contact);
            assert_eq!(&stitch.points()[2..], &points[2..]);
            assert!(
                stitch.points()[..3]
                    .windows(2)
                    .all(|p| p[0].distance(p[1]) > 0. && p[0].distance(p[1]) <= 0.7)
            );
            assert!(stitch.assets_current());
            assert!(
                c.prove_ground_cursor_stitch(snapshot.clone(), &|| false, |a, b| a.point
                    != current.point
                    || b == clipped.next)
                    .is_none()
            );
            assert!(
                c.prove_ground_cursor_stitch(snapshot.clone(), &|| true, |_, _| true)
                    .is_none()
            );
            let mut stale = snapshot.clone();
            let stale_token = stale.route.checked_install_proof.as_mut().unwrap();
            Arc::make_mut(&mut stale_token.assets)
                .assets
                .values_mut()
                .next()
                .unwrap()
                .0 ^= 1;
            assert!(
                c.prove_ground_cursor_stitch(stale, &|| false, |_, _| true)
                    .is_none()
            );
            let mut unsupported = snapshot;
            unsupported.origin_surface.kind = crate::detour::SurfaceKind::Unknown;
            assert!(
                c.prove_ground_cursor_stitch(unsupported, &|| false, |_, _| true)
                    .is_none()
            );
            // Model the next actually emitted movement with its captured
            // budget. Do not snap the preceding partial receipt to a point.
            let c = c.with_maximum_step(0.7015534);
            let second = c
                .next_step_with_3d_arrival(current, goal, 3.75, LocomotionMode::Ground, true)
                .unwrap()
                .unwrap();
            assert!(c.strictly_clear_ground_step(current, second.next));
            assert_eq!(
                second.next, points[2],
                "later exact receipt makes an exact remaining suffix available"
            );
            assert_eq!(c.installed_route_revision(), Some(revision));
        }
    }

    #[test]
    #[ignore = "requires WOW_TEST_DATA extracted terrain, MMAP and VMAP"]
    fn recorded_clipped_corner_requires_exact_supported_departure() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let c = lookahead_asset_controller(&root);
        // Coldridge 2160, observed strip and the budgets for moves 330 and 331.
        let start = WorldPosition {
            map: 0,
            point: Vec3::new(-6_090.374_5, 46.726_814, 413.431_64),
            orientation: 0.750_450_73,
        };
        let contact = Vec3::new(-6_089.866_7, 47.199_997, 413.358_58);
        let onward = Vec3::new(-6_089.173_3, 47.199_997, 413.441_68);
        let goal = Vec3::new(-5_590.81, -523.344, 399.735);
        let scope = GroundStaticJoinRequest {
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
            current: start,
            destination: goal,
            maximum_step: 0.7,
            acceptable_range: 3.75,
            use_3d_arrival: true,
        };
        let points = vec![start.point, contact, onward];
        let xyz: Vec<_> = points.iter().map(|p| [p.x, p.y, p.z]).collect();
        let surfaces = c.navigation.as_ref().unwrap().route_surfaces(0, &xyz);
        let mut hint = planned_route(0, goal, points, surfaces).unwrap();
        hint.replan_at_end = true;
        hint.connector_prefix_len = xyz.len();
        let first = c
            .checked_ground_horizon(&hint, scope, &|| false, |_, _| true)
            .unwrap();
        assert_eq!(first.segment.points(), &[start.point, contact, onward]);
        let install = |c: &MovementController| {
            c.install_checked_horizon_route_with_proof(
                first.segment.clone(),
                start.point,
                first.checked_install_proof(),
            )
        };
        let step = |c: &MovementController, pose| {
            c.next_step_with_3d_arrival(pose, goal, 3.75, LocomotionMode::Ground, true)
        };
        let budget = 0.693_467_56;
        let following = 0.707_617_46;
        let req = GroundStaticJoinRequest {
            maximum_step: budget,
            ..scope
        };
        let c = c.with_maximum_step(budget);
        install(&c);
        let original = step(&c, start).unwrap().unwrap();
        let clipped = WorldPosition {
            point: original.next,
            ..start
        };
        assert_eq!(clipped.point, Vec3::new(-6_089.871, 47.196_014, 413.359_56));
        assert_ne!(clipped.point, contact);
        assert!(checked_horizon_contact_matches(clipped.point, contact));
        assert!(c.strictly_clear_ground_step(start, original.next));
        // The clipped-to-onward chord cuts across unsupported ground.
        let skipped = c.isolated_probe(budget);
        install(&skipped);
        assert_eq!(step(&skipped, start).unwrap().unwrap().next, original.next);
        // The same cap ends before the onward polygon. That shorter preview
        // does not establish whether the complete bend can be skipped.
        let predicted = c.isolated_probe(budget);
        install(&predicted);
        assert_eq!(
            step(&predicted, start).unwrap().unwrap().next,
            original.next
        );
        if let Ok(Some(preview)) = step(&predicted, clipped) {
            assert_ne!(preview.next, onward);
        }
        let skipped = skipped.with_maximum_step(following);
        assert!(matches!(
            step(&skipped, clipped),
            Err(NavigationError::FloorDiscontinuity)
        ));
        let corner = lock_recover(&skipped.geometry)
            .as_ref()
            .unwrap()
            .sample
            .as_ref()
            .unwrap()
            .unsupported_corner
            .unwrap();
        assert_eq!((corner.x, corner.y), (contact.x, contact.y));
        assert_ne!(corner.z, contact.z);
        assert!(c.skipped_corner_assets(clipped, contact, onward).is_some());
        assert!(
            c.skipped_corner_assets(
                clipped,
                Vec3 {
                    y: contact.y - 0.001,
                    ..contact
                },
                onward
            )
            .is_none()
        );
        assert!(
            c.skipped_corner_assets(clipped, contact, start.point)
                .is_none()
        );
        assert!(
            c.skipped_corner_assets(
                WorldPosition {
                    point: contact,
                    ..clipped
                },
                contact,
                onward
            )
            .is_none()
        );
        assert!(
            c.checked_contact_split(req, original, 0, None, |_| false)
                .is_none()
        );
        assert!(
            c.checked_contact_split(req, original, 1, None, |_| true)
                .is_none()
        );
        assert!(
            c.checked_contact_split(
                GroundStaticJoinRequest {
                    maximum_step: 0.1,
                    ..req
                },
                original,
                0,
                None,
                |_| true
            )
            .is_none()
        );
        let split = c
            .checked_contact_split(req, original, 0, None, |_| true)
            .expect("prove a short first leg before skipping the corner");
        assert_eq!(split.contact, contact);
        assert_eq!(split.onward, onward);
        assert!(start.point.distance(split.short.next) < budget);
        assert!(c.strictly_clear_ground_step(start, split.short.next));
        let receipt = WorldPosition {
            point: split.short.next,
            ..start
        };
        let next = GroundStaticJoinRequest {
            current: receipt,
            maximum_step: following,
            ..req
        };
        let c = c.with_maximum_step(following);
        let exact = step(&c, receipt).unwrap().unwrap();
        assert_eq!(exact.next, contact);
        assert!(!c.checked_contact_after_receipt(
            GroundStaticJoinRequest {
                current: clipped,
                ..next
            },
            &split,
            exact,
            None,
            |_| true
        ));
        assert!(!c.checked_contact_after_receipt(
            GroundStaticJoinRequest {
                maximum_step: 0.1,
                ..next
            },
            &split,
            exact,
            None,
            |_| true
        ));
        assert!(!c.checked_contact_after_receipt(next, &split, exact, None, |_| false));
        assert!(c.checked_contact_after_receipt(next, &split, exact, None, |_| true));
        let at = WorldPosition {
            point: exact.next,
            ..receipt
        };
        assert_eq!(step(&c, at).unwrap().unwrap().next, onward);
        assert!(c.strictly_clear_ground_step(at, onward));
        install(&c);
        assert!(!c.checked_contact_scope_current(&split, next));
    }

    #[test]
    #[ignore = "requires WOW_TEST_DATA extracted terrain, MMAP and VMAP"]
    fn recorded_terminal_planar_gap_requires_checked_split() {
        check_recorded_planar_gap(false);
    }

    #[test]
    #[ignore = "requires WOW_TEST_DATA extracted terrain, MMAP and VMAP"]
    fn recorded_intermediate_planar_gap_requires_checked_split() {
        check_recorded_planar_gap(true);
    }

    fn check_recorded_planar_gap(intermediate: bool) {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let c = lookahead_asset_controller(&root);
        // Recorded 2160 clips at a surface transition and a strip boundary.
        let (origin, contact, onward, budget) = if intermediate {
            (
                Vec3::new(-6117.1025, 77.77278, 416.18805),
                Vec3::new(-6116.453, 78.002785, 416.07303),
                Vec3::new(-6115.8037, 78.23291, 415.95804),
                0.6899109,
            )
        } else {
            (
                Vec3::new(-6153.626, 78.090065, 414.33124),
                Vec3::new(-6153.102, 77.62944, 414.36392),
                Vec3::new(-6153.3525, 76.983116, 414.30643),
                0.6896397,
            )
        };
        let start = WorldPosition {
            map: 0,
            point: origin,
            orientation: -0.72,
        };
        let goal = Vec3::new(-5590.81, -523.344, 399.735);
        let request = GroundStaticJoinRequest {
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
            current: start,
            destination: goal,
            maximum_step: 0.7,
            acceptable_range: 3.75,
            use_3d_arrival: true,
        };
        let strip = |from: WorldPosition, end: Vec3| {
            let mut points = vec![from.point, end];
            if intermediate {
                points.push(onward);
            }
            let xyz: Vec<_> = points.iter().map(|p| [p.x, p.y, p.z]).collect();
            let surfaces = c.navigation.as_ref().unwrap().route_surfaces(0, &xyz);
            let mut hint = planned_route(0, goal, points, surfaces).unwrap();
            hint.replan_at_end = true;
            hint.connector_prefix_len = xyz.len();
            let proof = c
                .checked_ground_horizon(
                    &hint,
                    GroundStaticJoinRequest {
                        current: from,
                        ..request
                    },
                    &|| false,
                    |_, _| true,
                )
                .expect("strict strip");
            assert_eq!(
                proof.endpoint.point,
                if intermediate { onward } else { end }
            );
            proof
        };
        let first = strip(start, contact);
        let successor = (!intermediate).then(|| strip(first.endpoint, onward));
        let prepared = successor.as_ref();
        let token = first.checked_install_proof().unwrap();
        c.install_checked_horizon_route_with_proof(first.segment, start.point, Some(token));
        let request = GroundStaticJoinRequest {
            maximum_step: budget,
            ..request
        };
        let c = c.with_maximum_step(request.maximum_step);
        let original = c
            .next_step_with_3d_arrival(start, goal, 3.75, LocomotionMode::Ground, true)
            .unwrap()
            .unwrap();
        let clipped = WorldPosition {
            point: original.next,
            ..start
        };
        assert!(original.next.distance(contact) > 0.01);
        assert!((original.next.x - contact.x).hypot(original.next.y - contact.y) < 0.01);
        if !intermediate {
            assert!(
                c.checked_horizon_endpoint_needs_replan(clipped, goal),
                "{original:?}"
            );
            assert!(!c.local_connector_end_reached(clipped, goal));
            assert!(c.checked_horizon_endpoint_residual(clipped, goal).is_none());
            assert!(
                c.checked_contact_split(request, original, 0, None, |_| true)
                    .is_none()
            );
        }
        assert!(
            c.checked_contact_split(request, original, 0, prepared, |_| false)
                .is_none()
        );
        let split = c
            .checked_contact_split(request, original, 0, prepared, |_| true)
            .expect("avoid uncommandable gap");
        assert_eq!(split.contact, contact);
        assert!(c.strictly_clear_ground_step(start, split.short.next));
        let receipt = WorldPosition {
            point: split.short.next,
            ..start
        };
        let next_request = GroundStaticJoinRequest {
            current: receipt,
            maximum_step: 0.68,
            ..request
        };
        let c = c.with_maximum_step(next_request.maximum_step);
        let exact = c
            .next_step_with_3d_arrival(receipt, goal, 3.75, LocomotionMode::Ground, true)
            .unwrap()
            .unwrap();
        assert_eq!(exact.next, contact);
        let valid = |req, successor| {
            c.checked_contact_after_receipt(req, &split, exact, successor, |_| true)
        };
        assert!(!valid(
            GroundStaticJoinRequest {
                maximum_step: 0.1,
                ..next_request
            },
            prepared
        ));
        assert_eq!(valid(next_request, None), intermediate);
        assert!(valid(next_request, prepared));
        if !intermediate {
            assert!(c.local_connector_end_reached(first.endpoint, goal));
        }
    }

    #[test]
    fn independent_vision_asset_evidence_detects_replacement_and_conflicting_identity() {
        let path = std::env::temp_dir().join(format!("wow-vision-assets-{}", std::process::id()));
        std::fs::write(&path, b"one").unwrap();
        let first = crate::terrain::asset_identity(&path).unwrap();
        let mut proof = VisionAssetEvidence {
            origin_surface: None,
            assets: Default::default(),
        };
        assert!(proof.collect([(path.clone(), first)]));
        assert!(proof.current());
        let mut retained = proof.clone();
        assert!(retained.include_current_survey(&proof));
        let other = path.with_extension("other");
        std::fs::write(&other, b"other").unwrap();
        let mut second = proof.clone();
        second.assets.clear();
        assert!(second.collect([(
            other.clone(),
            crate::terrain::asset_identity(&other).unwrap()
        )]));
        assert!(!retained.include_current_survey(&second));
        assert!(second.collect([(path.clone(), first)]));
        assert!(retained.include_current_survey(&second));
        std::fs::remove_file(other).unwrap();
        assert!(!retained.current());
        assert!(!retained.include_current_survey(&proof));
        std::fs::write(&path, b"replacement").unwrap();
        assert!(!proof.current());
        assert!(!proof.collect([(path.clone(), crate::terrain::asset_identity(&path).unwrap())]));
        std::fs::remove_file(path).unwrap();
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
    fn route_work_has_no_age_input_and_remains_valid_without_cancellation() {
        let result = within_route_planning_budget(&|| false, |_| Ok(()));
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn route_work_exhaustion_is_deterministic_and_fails_closed() {
        let work = PlanningWork {
            checked: AtomicU64::new(MAX_ROUTE_PLANNING_CHECKPOINTS - 1),
        };
        assert!(work.take_checkpoint());
        assert!(!work.take_checkpoint());
        assert!(work.exhausted());
    }

    #[test]
    fn cancellation_during_route_planning_rejects_even_a_successful_result() {
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let result = within_route_planning_budget(
            &|| cancelled.load(Ordering::Relaxed),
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
                within_route_planning_budget::<()>(&|| false, |_| { Err(error.into()) }),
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

    #[test]
    fn local_connector_fallback_keeps_prior_partial() {
        let start = Vec3::new(0., 0., 0.);
        let first = Vec3::new(2., 0., 0.);
        let goal = Vec3::new(10., 0., 0.);
        let mut prior = planned_route(0, goal, vec![start, first], vec![None; 2]).unwrap();
        prior.replan_at_end = true;
        let mut alternate =
            planned_route(0, goal, vec![start, Vec3::new(4., 1., 0.)], vec![None; 2]).unwrap();
        alternate.replan_at_end = true;
        let mut best = Some(prior.clone());
        assert!(preserve_connector_fallback(alternate, &mut best).is_none());
        assert_eq!(best.as_ref().unwrap().points, prior.points);
        let mut extension = prior.clone();
        extension.points.push(Vec3::new(4., 0., 0.));
        extension.surfaces.push(None);
        assert!(preserve_connector_fallback(extension.clone(), &mut best).is_none());
        assert_eq!(best.as_ref().unwrap().points, extension.points);
        extension.replan_at_end = false;
        extension.points.push(goal);
        extension.surfaces.push(None);
        assert!(preserve_connector_fallback(extension, &mut best).is_some());
    }

    #[test]
    fn local_connector_target_follows_polyline_and_short_corridor() {
        let start = Vec3::new(0., 0., 0.);
        let corner = Vec3::new(2., 0., 0.);
        let goal = Vec3::new(2., 8., 0.);
        let blocked = Vec3::new(2., 1., 0.);
        assert_eq!(
            local_connector_targets(start, &[start, corner, goal], blocked).unwrap(),
            vec![Vec3::new(2., 5., 0.), goal]
        );
        assert_eq!(
            local_connector_targets(start, &[start, corner], blocked).unwrap(),
            vec![corner]
        );
        let geometry = LocalConnectorGeometry {
            graph: None,
            start: WorldPosition {
                map: 0,
                point: start,
                orientation: 0.,
            },
            destination: goal,
            targets: vec![goal],
            base_points: vec![start, corner, goal],
            blocked_arc: 3.,
            blocked: (
                WorldPosition {
                    map: 0,
                    point: corner,
                    orientation: 0.,
                },
                blocked,
            ),
        };
        assert!(geometry.score(blocked) > blocked.distance(goal));
    }

    // Independently defined, translated obstacle geometry. This drives the
    // production grid search and cutoff policy, not the deployed asset proof.
    // The recorded asset replay separately exercises actual MMAP/VMAP checks.
    fn synthetic_connector_geometry(
        start: WorldPosition,
        destination: Vec3,
        obstacle_x: f32,
    ) -> LocalConnectorGeometry {
        let blocked = Vec3::new(obstacle_x, start.point.y, start.point.z);
        LocalConnectorGeometry {
            graph: None,
            start,
            destination,
            targets: local_connector_targets(start.point, &[start.point, destination], blocked)
                .unwrap(),
            base_points: vec![start.point, destination],
            blocked_arc: (obstacle_x - start.point.x).abs(),
            blocked: (
                WorldPosition {
                    point: Vec3::new(obstacle_x - 0.25, blocked.y, blocked.z),
                    ..start
                },
                blocked,
            ),
        }
    }

    fn synthetic_connector_leg(
        pose: WorldPosition,
        next: Vec3,
        clear: &impl Fn(Vec3) -> bool,
    ) -> Option<(WorldPosition, PlannedRoute)> {
        let count = (pose.point.distance(next) / 0.15).ceil() as usize;
        if count == 0 {
            return None;
        }
        let points: Vec<_> = (0..=count)
            .map(|index| {
                let f = index as f32 / count as f32;
                Vec3::new(
                    pose.point.x + (next.x - pose.point.x) * f,
                    pose.point.y + (next.y - pose.point.y) * f,
                    pose.point.z + (next.z - pose.point.z) * f,
                )
            })
            .collect();
        if !points.iter().copied().all(clear) {
            return None;
        }
        Some((
            WorldPosition {
                point: next,
                ..pose
            },
            planned_route(pose.map, next, points, vec![None; count + 1]).ok()?,
        ))
    }

    #[test]
    fn local_connector_coordinate_free_two_obstacles_and_replan() {
        use std::cell::Cell;
        for translation in [(0., 0.), (73.5, -24.25)] {
            let (ox, oy) = translation;
            let start = WorldPosition {
                map: 0,
                point: Vec3::new(ox, oy, 0.),
                orientation: 0.,
            };
            let destination = Vec3::new(ox + 16., oy, 0.);
            let clear = |p: Vec3| {
                let x = p.x - ox;
                let y = p.y - oy;
                y.abs() <= 5.
                    && !((3.0..=5.0).contains(&x) && y.abs() <= 1.0)
                    && !((9.0..=11.0).contains(&x) && y.abs() <= 1.0)
            };
            let first_geometry = synthetic_connector_geometry(start, destination, ox + 3.);
            let expired = Cell::new(false);
            let mut stats = LocalConnectorStats::default();
            let prefix = search_local_connector(
                &first_geometry,
                None,
                LocalConnectorSearchControl {
                    profile: LocalConnectorSearchProfile::Legacy,
                    cancelled: &|| false,
                    expired: &|| expired.get(),
                    admit: &|_| true,
                },
                |pose, point| {
                    let checked = synthetic_connector_leg(pose, point, &clear)?;
                    if checked.0.point.x >= ox + 6. {
                        expired.set(true);
                    }
                    Some(checked)
                },
                |_, _| None,
                &mut stats,
            )
            .expect("prior checked advancement survives optional cutoff");
            assert!(prefix.requires_replan_at_end());
            assert!(prefix.exact_connector_terminal);
            assert_eq!(prefix.destination, destination);
            let end = *prefix.points.last().unwrap();
            assert!(end.x >= ox + 6. && end.x < ox + 9.);
            assert!(prefix.points.iter().copied().all(&clear));
            assert!(prefix.integrity_issue().is_none());
            let resume = WorldPosition {
                point: end,
                ..start
            };
            let second_geometry = synthetic_connector_geometry(resume, destination, ox + 9.);
            let joined = search_local_connector(
                &second_geometry,
                None,
                LocalConnectorSearchControl {
                    profile: LocalConnectorSearchProfile::Legacy,
                    cancelled: &|| false,
                    expired: &|| false,
                    admit: &|_| true,
                },
                |pose, point| synthetic_connector_leg(pose, point, &clear),
                |pose, prefix| {
                    let (_, leg) = synthetic_connector_leg(pose, destination, &clear)?;
                    append_local_connector_leg(prefix, leg)
                },
                &mut LocalConnectorStats::default(),
            )
            .expect("second connector can resume the original destination");
            assert!(!joined.requires_replan_at_end());
            assert_eq!(joined.destination, destination);
            assert_eq!(joined.points.last(), Some(&destination));
            assert!(joined.points.iter().copied().all(&clear));
            assert!(joined.integrity_issue().is_none());
        }
    }

    #[test]
    fn local_connector_rejected_complete_candidate_tries_distinct_proven_alternative() {
        use std::cell::{Cell, RefCell};
        let start = WorldPosition {
            map: 0,
            point: Vec3::new(0., 0., 0.),
            orientation: 0.,
        };
        let destination = Vec3::new(12., 0., 0.);
        let geometry = synthetic_connector_geometry(start, destination, 3.);
        let clear = |p: Vec3| p.y.abs() <= 5. && !((3.0..=5.0).contains(&p.x) && p.y.abs() <= 1.);
        let attempted = RefCell::new(Vec::<PlannedRoute>::new());
        let cancelled = Cell::new(false);
        let run = |admit: &dyn Fn(&PlannedRoute) -> bool, expired: &dyn Fn() -> bool| {
            search_local_connector(
                &geometry,
                None,
                LocalConnectorSearchControl {
                    profile: LocalConnectorSearchProfile::Legacy,
                    cancelled: &|| cancelled.get(),
                    expired,
                    admit,
                },
                |pose, point| synthetic_connector_leg(pose, point, &clear),
                |pose, prefix| {
                    let (_, leg) = synthetic_connector_leg(pose, destination, &clear)?;
                    append_local_connector_leg(prefix, leg)
                },
                &mut LocalConnectorStats::default(),
            )
        };
        let result = run(
            &|plan| {
                let mut seen = attempted.borrow_mut();
                if seen.iter().any(|prior| prior == plan) {
                    return false;
                }
                seen.push(plan.clone());
                seen.len() > 1
            },
            &|| false,
        )
        .expect("another distinct proven candidate");
        let tried = attempted.borrow();
        assert_eq!(tried.len(), 2);
        assert_ne!(tried[0], tried[1]);
        assert_eq!(result, tried[1]);
        assert_eq!(result.destination, destination);
        assert!(result.points.iter().copied().all(&clear));
        assert!(result.integrity_issue().is_none());
        drop(tried);
        assert!(run(&|_| false, &|| false).is_none());
        assert!(run(&|_| panic!("no proof before expiry"), &|| true).is_none());
        assert!(
            run(
                &|_| {
                    cancelled.set(true);
                    true
                },
                &|| false
            )
            .is_none()
        );
    }

    #[test]
    fn local_connector_budget_and_cancellation_fail_closed() {
        use std::cell::Cell;
        let start = WorldPosition {
            map: 0,
            point: Vec3::new(0., 0., 0.),
            orientation: 0.,
        };
        let geometry = synthetic_connector_geometry(start, Vec3::new(12., 0., 0.), 3.);
        let mut stats = LocalConnectorStats::default();
        assert!(
            search_local_connector(
                &geometry,
                None,
                LocalConnectorSearchControl {
                    profile: LocalConnectorSearchProfile::Legacy,
                    cancelled: &|| false,
                    expired: &|| true,
                    admit: &|_| true
                },
                |_, _| panic!("budget already expired"),
                |_, _| None,
                &mut stats
            )
            .is_none()
        );
        assert_eq!(stats.expanded, 0);
        assert!(
            search_local_connector(
                &geometry,
                None,
                LocalConnectorSearchControl {
                    profile: LocalConnectorSearchProfile::Legacy,
                    cancelled: &|| false,
                    expired: &|| false,
                    admit: &|_| true
                },
                |_, _| None,
                |_, _| None,
                &mut LocalConnectorStats::default()
            )
            .is_none()
        );
        let cancelled = Cell::new(false);
        assert!(
            search_local_connector(
                &geometry,
                None,
                LocalConnectorSearchControl {
                    profile: LocalConnectorSearchProfile::Legacy,
                    cancelled: &|| cancelled.get(),
                    expired: &|| false,
                    admit: &|_| true
                },
                |pose, point| {
                    let leg = synthetic_connector_leg(pose, point, &|_| true);
                    cancelled.set(true);
                    leg
                },
                |_, _| None,
                &mut LocalConnectorStats::default()
            )
            .is_none()
        );
    }

    #[test]
    fn local_connector_partial_endpoint_requires_replan_not_arrival() {
        let controller =
            MovementController::new(TerrainSampler::new(std::env::temp_dir()).unwrap());
        let mut pose = WorldPosition {
            map: 0,
            point: Vec3::new(0., 0., 0.),
            orientation: 0.,
        };
        let end = Vec3::new(4., 0., 0.);
        let goal = Vec3::new(14., 0., 0.);
        let mut prefix = planned_route(0, goal, vec![pose.point, end], vec![None; 2]).unwrap();
        prefix.replan_at_end = true;
        prefix.connector_prefix_len = prefix.points.len();
        controller.install_route(prefix, pose.point);
        assert!(controller.route_is_ready(pose, goal));
        assert!(!controller.local_connector_end_reached(pose, goal));
        assert!(controller.remaining_route_estimate(pose, goal).is_none());
        pose.point = end;
        assert!(controller.local_connector_end_reached(pose, goal));
        assert!(!controller.route_is_ready(pose, goal));
        assert_eq!(
            controller
                .preview_installed_prefix(
                    pose,
                    goal,
                    3.,
                    true,
                    GroundPreviewOptions::default(),
                    &|| false
                )
                .unwrap()
                .completion,
            GroundPreviewCompletion::ConnectorEnd
        );
        assert!(!controller.local_connector_end_reached(pose, Vec3::new(0., 0., 0.)));
    }

    struct RecordedConnectorCase {
        label: &'static str,
        start: Vec3,
        destination: Vec3,
        orientation: f32,
        maximum_step: f32,
        arrival_range: f32,
    }

    impl RecordedConnectorCase {
        // A route rejection does not always contain the original step budget
        // or arrival metric. Use explicitly documented replay defaults then.
        fn default_settings(
            label: &'static str,
            start: Vec3,
            destination: Vec3,
            orientation: f32,
        ) -> Self {
            Self {
                label,
                start,
                destination,
                orientation,
                maximum_step: 0.7,
                arrival_range: 3.,
            }
        }
    }

    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn recorded_anvilmar_local_connector_stairs() {
        let stairs_goal = Vec3::new(-6363., 567.085, 385.851);
        let southern_goal = Vec3::new(-6216.53, 339.002, 383.454);
        let stair_start = Vec3::new(-6086.6836, 372.75735, 394.87854);
        let cases = [
            RecordedConnectorCase {
                label: "stairs blocked captured settings",
                start: stair_start,
                destination: stairs_goal,
                orientation: -2.9045482,
                maximum_step: 0.6589596,
                arrival_range: 5.,
            },
            RecordedConnectorCase::default_settings(
                "stairs blocked common settings",
                stair_start,
                stairs_goal,
                -2.9045482,
            ),
            RecordedConnectorCase::default_settings(
                "stairs approach 1",
                Vec3::new(-6079.603, 378.0925, 393.5995),
                southern_goal,
                0.,
            ),
            RecordedConnectorCase::default_settings(
                "stairs approach 2",
                Vec3::new(-6079.443, 378.2867, 393.5995),
                stairs_goal,
                0.,
            ),
        ];
        replay_anvilmar_connectors(&cases);
    }

    #[test]
    fn ground_z_contract_does_not_promote_missing_assets_to_verified_support() {
        let dir =
            std::env::temp_dir().join(format!("wow-ground-z-contract-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let controller = MovementController::new(TerrainSampler::new(&dir).unwrap());
        let position = WorldPosition {
            map: 9999,
            point: Vec3::new(0., 0., 123.),
            orientation: 0.,
        };
        assert!(matches!(
            controller.resolve_ground_z(position, GroundZMode::AuthoredWaypoint, &|| false),
            Err(NavigationError::MissingNavigationData)
        ));
        assert!(
            controller
                .resolve_ground_z(position, GroundZMode::MapMarker, &|| false)
                .is_err()
        );
        assert!(
            controller
                .resolve_ground_z(position, GroundZMode::TerrainOnly, &|| false)
                .is_err()
        );
        let reference = controller
            .resolve_ground_z(
                position,
                GroundZMode::RoutedContact {
                    current: position,
                    navigation: None,
                    route_reference: None,
                },
                &|| false,
            )
            .unwrap();
        assert_eq!(reference.point, position.point);
        assert_eq!(reference.evidence, GroundZEvidence::RouteReference);
        assert!(!controller.positively_checked_ground_step(position, reference.point));
        assert!(matches!(
            controller.resolve_ground_z(
                position,
                GroundZMode::PhysicalSupport(crate::vmap::GroundAgent {
                    radius: 0.5,
                    height: 2.,
                    slope_degrees: 45.,
                    climb: 0.5
                }),
                &|| false
            ),
            Err(NavigationError::LocalGeometryUnknown)
        ));
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn recorded_anvilmar_supplemental_stair_survey_checks_departure() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = lookahead_asset_controller(&root).with_maximum_step(0.7);
        // The existing captured blocked staircase and lower approach poses.
        let cases = [
            (
                WorldPosition {
                    map: 0,
                    point: Vec3::new(-6086.6836, 372.75735, 394.87854),
                    orientation: -2.9045482,
                },
                Vec3::new(-6363., 567.085, 385.851),
            ),
            (
                WorldPosition {
                    map: 0,
                    point: Vec3::new(-6079.603, 378.0925, 393.5995),
                    orientation: 0.,
                },
                Vec3::new(-6216.53, 339.002, 383.454),
            ),
        ];
        let mut checked = 0;
        for (pose, goal) in cases {
            let (frame, assets) = controller
                .sample_supplemental_local_vision(pose, goal, &|_| false, &|| false)
                .expect("bounded supplemental sample");
            assert_eq!(frame.origin, pose);
            assert_eq!(frame.facing, pose.orientation + std::f32::consts::PI);
            assert!(
                assets.is_some_and(|assets| assets.current() && assets.origin_surface().is_some())
            );
            assert!(
                frame.static_clearance[8..]
                    .iter()
                    .flatten()
                    .all(|&clearance| clearance == StaticClearance::Unknown)
            );
            let openings = frame.verified_opening_candidates_toward(goal);
            assert!(openings.len() <= 4);
            eprintln!(
                "actual supplemental origin={pose:?} goal={goal:?} corridors={:?} openings={openings:?}",
                frame.ranked_connected_corridors()
            );
            for via in openings {
                let Ok(plan) = controller.plan_ground_route_via(pose, via, goal, &|| false) else {
                    continue;
                };
                let request = GroundStaticJoinRequest {
                    context: GroundPreviewContext {
                        stamp: ValidityStamp::default(),
                        character: 1,
                    },
                    current: pose,
                    destination: goal,
                    maximum_step: 0.7,
                    acceptable_range: 3.,
                    use_3d_arrival: true,
                };
                if let Some(proof) =
                    controller.checked_ground_horizon(&plan, request, &|| false, |_, _| true)
                {
                    // Actual exact checked departure, not merely a surveyed opening.
                    assert!(proof.endpoint.point.distance(pose.point) > 0.01);
                    eprintln!(
                        "actual supplemental checked via={via:?} endpoint={:?}",
                        proof.endpoint
                    );
                    checked += 1;
                    break;
                }
            }
        }
        assert!(
            checked > 0,
            "neither captured origin supplied a checked supplemental route"
        );
    }

    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn recorded_anvilmar_reverse_stair_checked_horizons_reach_lower_interior() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = lookahead_asset_controller(&root).with_maximum_step(0.7);
        let mut pose = WorldPosition {
            map: 0,
            point: Vec3::new(-6100.157, 370.0472, 395.541),
            orientation: 0.,
        };
        let destination = Vec3::new(-6079.603, 378.0925, 393.5995);
        let mut hint = controller
            .plan_route_cancellable(pose, destination, &|| false)
            .unwrap();
        for index in 0..12 {
            if pose.point.distance(destination) <= 0.5 {
                assert!(pose.point.z < 394.);
                return;
            }
            let request = GroundStaticJoinRequest {
                context: GroundPreviewContext {
                    stamp: ValidityStamp::default(),
                    character: 1,
                },
                current: pose,
                destination,
                maximum_step: 0.7,
                acceptable_range: 0.5,
                use_3d_arrival: true,
            };
            let horizon = controller
                .checked_ground_horizon(&hint, request, &|| false, |_, _| true)
                .unwrap_or_else(|| {
                    panic!(
                        "descent fails closed before horizon {index} at {:?}",
                        pose.point
                    )
                });
            let end = horizon.endpoint;
            controller.install_route(horizon.segment, pose.point);
            for _ in 0..32 {
                if pose.point.distance(destination) <= 0.5
                    || controller.local_connector_end_reached(pose, destination)
                {
                    break;
                }
                let next = controller
                    .next_step_with_3d_arrival(pose, destination, 0.5, LocomotionMode::Ground, true)
                    .unwrap_or_else(|error| {
                        panic!("descent step fails closed at {:?}: {error:?}", pose.point)
                    })
                    .expect("positive descent step")
                    .next;
                assert!(controller.positively_checked_ground_step(pose, next));
                joined_replay_advance_pose(&mut pose, next);
            }
            assert!(pose.point.distance(end.point) <= LOCAL_CONNECTOR_END_RANGE);
            if pose.point.distance(destination) <= 0.5 {
                assert!(pose.point.z < 394.);
                return;
            }
            hint = horizon
                .continuation_hint
                .expect("lower-interior continuation hint");
        }
        panic!("descent did not reach lower interior: {:?}", pose.point);
    }

    #[test]
    fn horizon_execution_identity_distinguishes_same_points_on_different_surfaces() {
        let points = vec![Vec3::new(0., 0., 0.), Vec3::new(1., 0., 0.)];
        let surface = RouteSurface {
            identity: crate::detour::SurfaceIdentity {
                map_id: 0,
                tile: [1, 2, 0],
                polygon: 7,
            },
            asset_identity: (1, std::time::SystemTime::UNIX_EPOCH),
            height: 0.,
            kind: crate::detour::SurfaceKind::Ground,
            flags: 1,
            area: 1,
        };
        let a = planned_route(0, points[1], points.clone(), vec![Some(surface); 2]).unwrap();
        let mut different_surface = a.clone();
        different_surface.surfaces[1]
            .as_mut()
            .unwrap()
            .identity
            .polygon += 1;
        assert_eq!(a.points(), different_surface.points());
        assert_ne!(a, different_surface);
        let mut asset_changed = a.clone();
        asset_changed.surfaces[0].as_mut().unwrap().asset_identity.0 += 1;
        assert_ne!(a, asset_changed);
        let mut different_corners = a.clone();
        different_corners.connector_prefix_len = 2;
        assert_ne!(a, different_corners);
        let mut partial = a.clone();
        partial.replan_at_end = true;
        assert_ne!(a, partial);
        let mut goal_changed = a.clone();
        goal_changed.destination.x += 2.;
        assert_ne!(a, goal_changed);
        let mut map_changed = a.clone();
        map_changed.map += 1;
        assert_ne!(a, map_changed);
        // This is the same full-identity pairing predicate as the engine
        // attempt cache, not an XYZ-only equality check.
        let cached = [
            (a.clone(), "first proof"),
            (different_surface.clone(), "second proof"),
        ];
        assert_eq!(
            cached
                .iter()
                .find(|(route, _)| route == &different_surface)
                .map(|(_, label)| *label),
            Some("second proof")
        );
        assert_eq!(a, a.clone());
    }

    #[test]
    fn checked_horizon_without_navigation_data_fails_closed() {
        let directory =
            std::env::temp_dir().join(format!("wow-horizon-missing-assets-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let controller = MovementController::new(TerrainSampler::new(&directory).unwrap());
        let current = WorldPosition {
            map: 9999,
            point: Vec3::new(0., 0., 0.),
            orientation: 0.,
        };
        let destination = Vec3::new(2., 0., 0.);
        let hint = planned_route(
            current.map,
            destination,
            vec![current.point, destination],
            vec![None, None],
        )
        .unwrap();
        let request = GroundStaticJoinRequest {
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
            current,
            destination,
            maximum_step: 0.7,
            acceptable_range: 0.1,
            use_3d_arrival: true,
        };
        assert!(
            controller
                .checked_ground_horizon(&hint, request, &|| false, |_, _| true)
                .is_none()
        );
        std::fs::remove_dir(&directory).unwrap();
    }

    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn checked_horizon_replays_exact_supported_origin_without_inventing_surface() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = lookahead_asset_controller(&root).with_maximum_step(0.7);
        // Actual terminal from the full engine indoor replay, where raw
        // projected start is 1.003 yards away and only origin metadata absent.
        let pose = WorldPosition {
            map: 0,
            point: Vec3::new(-6065.5366, 385.00305, 393.59668),
            orientation: -2.30607,
        };
        let destination = Vec3::new(-6222.47, 688.973, 385.002);
        let hint = controller
            .plan_route_cancellable(pose, destination, &|| false)
            .unwrap();
        assert!(hint.points()[0].distance(pose.point) > 1.);
        let request = GroundStaticJoinRequest {
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
            current: pose,
            destination,
            maximum_step: 0.7,
            acceptable_range: 5.,
            use_3d_arrival: true,
        };
        let mut horizon = controller
            .checked_ground_horizon(&hint, request, &|| false, |_, _| true)
            .expect("exact positive shape can be replayed with real missing origin metadata");
        assert_eq!(horizon.segment.points()[0], pose.point);
        assert!(horizon.segment.surfaces[0].is_none());
        assert!(
            horizon
                .segment
                .surfaces
                .iter()
                .skip(1)
                .all(|s| s.is_some_and(|s| s.kind == crate::detour::SurfaceKind::Ground))
        );
        assert!(
            horizon
                .segment
                .measurements(pose)
                .unwrap()
                .planned_polyline
                .three_d_yards
                <= 10.
        );
        assert!(controller.rebase_checked_ground_horizon(&mut horizon, pose));
        let corrected = WorldPosition {
            point: Vec3::new(pose.point.x + 0.05, pose.point.y, pose.point.z),
            ..pose
        };
        assert!(
            !controller.rebase_checked_ground_horizon(&mut horizon.clone(), corrected),
            "missing origin metadata may not authorize a shifted seam"
        );
        assert!(
            controller
                .checked_ground_horizon(&hint, request, &|| false, |_, _| false)
                .is_none()
        );
        assert!(
            controller
                .checked_ground_horizon(&hint, request, &|| true, |_, _| true)
                .is_none()
        );
    }

    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn checked_horizon_short_obstruction_prefix_is_not_arrival_and_long_prefix_is_capped() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = lookahead_asset_controller(&root).with_maximum_step(0.7);
        let pose = WorldPosition {
            map: 0,
            point: Vec3::new(-8908.877, -133.39398, 80.49638),
            orientation: 0.,
        };
        let destination = Vec3::new(-8947.64, -132.319, 83.7199);
        let hint = controller
            .plan_route_cancellable(pose, destination, &|| false)
            .unwrap();
        let request = GroundStaticJoinRequest {
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
            current: pose,
            destination,
            maximum_step: 0.7,
            acceptable_range: 5.,
            use_3d_arrival: true,
        };
        for steps in [3, 24] {
            let (_, mut prefix) = controller
                .positive_base_connector_seed(request, &hint, steps, &|| false, &|_, _| true)
                .unwrap();
            prefix.replan_at_end = true;
            let original_cost = prefix
                .measurements(pose)
                .unwrap()
                .planned_polyline
                .three_d_yards;
            let horizon = controller
                .checked_ground_horizon(&prefix, request, &|| false, |_, _| true)
                .unwrap();
            let arc = horizon
                .segment
                .measurements(pose)
                .unwrap()
                .planned_polyline
                .three_d_yards;
            assert_eq!(horizon.segment.destination, destination);
            assert!(horizon.segment.requires_replan_at_end());
            assert!(arc <= 10. && arc > 0.);
            if steps == 3 {
                assert!(arc < 3. && arc > 1.);
                assert!(
                    horizon.continuation_hint.is_none(),
                    "short obstruction seam is not fictitious goal arrival"
                );
            } else {
                assert!(original_cost > 10.);
                let tail = horizon
                    .continuation_hint
                    .expect("remaining exact source prefix");
                assert!(tail.requires_replan_at_end());
                assert_eq!(tail.destination, destination);
                assert_eq!(tail.points().first(), Some(&horizon.endpoint.point));
                let next = controller
                    .checked_ground_horizon(
                        &tail,
                        GroundStaticJoinRequest {
                            current: horizon.endpoint,
                            ..request
                        },
                        &|| false,
                        |_, _| true,
                    )
                    .unwrap();
                assert!(next.segment.requires_replan_at_end());
                assert!(
                    next.segment
                        .measurements(horizon.endpoint)
                        .unwrap()
                        .planned_polyline
                        .three_d_yards
                        <= 10.
                );
                assert!(next.continuation_hint.is_none());
            }
        }
    }

    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn checked_ground_horizon_real_open_route_preserves_goal_and_exact_seam() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = lookahead_asset_controller(&root).with_maximum_step(0.7);
        let mut pose = WorldPosition {
            map: 0,
            point: Vec3::new(-8908.877, -133.39398, 80.49638),
            orientation: 0.,
        };
        let destination = Vec3::new(-8947.64, -132.319, 83.7199);
        let mut hint = controller
            .plan_route_cancellable(pose, destination, &|| false)
            .unwrap();
        let request = |current| GroundStaticJoinRequest {
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
            current,
            destination,
            maximum_step: 0.7,
            acceptable_range: 5.,
            use_3d_arrival: true,
        };
        assert!(
            controller
                .checked_ground_horizon(&hint, request(pose), &|| true, |_, _| true)
                .is_none()
        );
        assert!(
            controller
                .checked_ground_horizon(&hint, request(pose), &|| false, |_, _| false)
                .is_none()
        );
        let mut received = false;
        for _ in 0..2 {
            let horizon = controller
                .checked_ground_horizon(&hint, request(pose), &|| false, |_, _| true)
                .expect("positive open horizon");
            received |= check_local_suffix_receipt(&controller, &horizon, request(pose));
            assert!(horizon.full_hint_cost > 10.);
            assert_eq!(horizon.segment.destination, destination);
            assert!(horizon.segment.requires_replan_at_end());
            assert!(
                horizon
                    .segment
                    .measurements(pose)
                    .unwrap()
                    .planned_polyline
                    .three_d_yards
                    <= 10.
            );
            assert_eq!(horizon.segment.points.last(), Some(&horizon.endpoint.point));
            let tail = horizon.continuation_hint.expect("unvalidated suffix");
            assert_eq!(tail.points.first(), Some(&horizon.endpoint.point));
            assert_eq!(tail.destination, destination);
            controller.install_route(horizon.segment, pose.point);
            for _ in 0..32 {
                if controller.local_connector_end_reached(pose, destination) {
                    break;
                }
                let next = controller
                    .next_step_with_3d_arrival(pose, destination, 5., LocomotionMode::Ground, true)
                    .unwrap()
                    .expect("checked step")
                    .next;
                assert!(controller.positively_checked_ground_step(pose, next));
                joined_replay_advance_pose(&mut pose, next);
            }
            assert!(controller.local_connector_end_reached(pose, destination));
            assert!(pose.point.distance(horizon.endpoint.point) <= LOCAL_CONNECTOR_END_RANGE);
            assert!(pose.point.distance(destination) > 5.);
            // Explicitly screen the exact proof seam, not an approximate
            // predicted actor position; engine acceptance remains separate.
            pose.point = horizon.endpoint.point;
            hint = tail;
        }
        assert!(
            received,
            "expected an exact physical portal on the open route"
        );
    }

    fn check_local_suffix_receipt(
        controller: &MovementController,
        horizon: &CheckedGroundHorizon,
        request: GroundStaticJoinRequest,
    ) -> bool {
        let mut local = horizon.clone();
        let graph = local.segment.corridor.take().unwrap();
        local.segment.pending_suffix = PendingSuffix::shared(&graph, &graph);
        assert!(PendingSuffix::shared(&graph, &[]).is_none());
        assert_eq!(local.segment, horizon.segment);
        assert!(!local.segment.same_admission_candidate(&horizon.segment));
        assert!(
            local
                .segment
                .same_admission_candidate(&local.segment.clone())
        );
        let mut untracked = local.segment.clone();
        untracked.pending_suffix = None;
        assert!(!untracked.same_admission_candidate(&local.segment));
        // Same execution points and surfaces do not identify a receipt graph.
        let mut separately_generated = horizon.segment.clone();
        separately_generated.corridor = Some(Arc::from(graph.as_ref().to_vec()));
        assert_eq!(separately_generated, horizon.segment);
        assert!(!separately_generated.same_admission_candidate(&horizon.segment));
        let mut independent_pending = local.segment.clone();
        independent_pending.pending_suffix = PendingSuffix::shared(&graph, &graph);
        assert_eq!(independent_pending, local.segment);
        assert!(!independent_pending.same_admission_candidate(&local.segment));
        let mut retained = local.continuation_hint.take().unwrap();
        retained.corridor = None;
        retained.pending_suffix = local.segment.pending_suffix.clone();
        let next_request = GroundStaticJoinRequest {
            current: local.endpoint,
            ..request
        };
        let mut tracker = DirectedCorridorTrack::from_horizon(&local).unwrap();
        assert!(!tracker.restore_received_suffix(&mut retained, next_request));
        assert!(retained.directed_corridor().is_none());
        let mut pose = request.current;
        controller.install_checked_horizon_route(local.segment, pose.point);
        let revision = controller.installed_route_revision().unwrap();
        for _ in 0..32 {
            if controller.local_connector_end_reached(pose, request.destination) {
                break;
            }
            let next = controller
                .next_step_with_3d_arrival(
                    pose,
                    request.destination,
                    request.acceptable_range,
                    LocomotionMode::Ground,
                    true,
                )
                .unwrap()
                .unwrap()
                .next;
            let to = WorldPosition {
                point: next,
                ..pose
            };
            if let Some(DirectedCorridorStep::Crossing(proof)) =
                tracker.checked_step(controller, revision, pose, to)
            {
                assert!(tracker.observed_occurrence().is_none());
                assert!(!tracker.restore_received_suffix(&mut retained, next_request));
                assert!(!tracker.accept_crossing(controller, proof, pose));
                assert!(tracker.accept_crossing(controller, proof, to));
                assert!(!tracker.accept_crossing(controller, proof, to));
                let mut wrong = next_request;
                wrong.context.character += 1;
                assert!(!tracker.restore_received_suffix(&mut retained, wrong));
                let mut different = retained.clone();
                different.pending_suffix = PendingSuffix::shared(&graph, &graph);
                assert!(!tracker.restore_received_suffix(&mut different, next_request));
                let mut competing = tracker.clone();
                competing.suffix = different.pending_suffix;
                assert!(!tracker.rebind(&competing));
                assert!(tracker.restore_received_suffix(&mut retained, next_request));
                assert!(retained.directed_corridor().is_some());
                return true;
            }
            joined_replay_advance_pose(&mut pose, next);
        }
        false
    }

    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn recorded_cave_positive_wmo_support_metadata_replays_exact_and_rejects_invalid_evidence() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = lookahead_asset_controller(&root).with_maximum_step(0.7);
        let start = WorldPosition {
            map: 0,
            point: Vec3::new(-6470.0537, 351.01093, 378.36942),
            orientation: -0.64916605,
        };
        let target = Vec3::new(start.point.x + 1., start.point.y + 1., start.point.z);
        let raw = controller
            .plan_route_cancellable(start, target, &|| false)
            .unwrap();
        let request = GroundStaticJoinRequest {
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
            current: start,
            destination: *raw.points.last().unwrap(),
            maximum_step: 0.7,
            acceptable_range: 0.05,
            use_3d_arrival: false,
        };
        let mut evidence = ExactGroundSupportChain::new();
        let (segments, end, arrived, _) = controller
            .prove_static_join_prefix_observed(
                &raw,
                request,
                StaticJoinProofLimits {
                    allow_connector_end: false,
                    require_clear: true,
                    required: 12,
                    preferred: 12,
                    cancelled: &|| false,
                    optional_cutoff: &|_| false,
                },
                &|_, _| true,
                &mut None,
                StaticJoinCapture {
                    support: Some(&mut evidence),
                    ..Default::default()
                },
            )
            .expect("two actual strict Clear steps to bounded projected endpoint");
        assert!(arrived);
        assert_eq!(segments.len(), 2);
        assert_eq!(end.point, Vec3::new(-6469.089, 351.9756, 378.32904));
        assert!(
            controller
                .checked_connector_segments(start, end.point, segments.clone(), &raw, &|| false)
                .is_none()
        );
        let request = GroundStaticJoinRequest {
            destination: end.point,
            ..request
        };
        let fallback = |evidence: &ExactGroundSupportChain| {
            controller.checked_connector_support_fallback(
                request,
                &segments,
                evidence,
                &|| false,
                &|_, _| true,
            )
        };
        let plan = fallback(&evidence).expect("same-support exact physical replay");
        assert_eq!(plan.points, vec![start.point, segments[0].1, segments[1].1]);
        assert!(plan.surfaces.iter().all(|s| s.is_some_and(
            |s| s.identity.polygon == 3550 && s.kind == crate::detour::SurfaceKind::Ground
        )));
        assert!((plan.surfaces[0].unwrap().height - start.point.z).abs() > 0.75);
        // Missing, stale, wrong map, wrong polygon/height, non-ground and
        // changed probe or seam evidence must fail, not get a new nearest floor.
        for variant in 0..9 {
            let mut bad = evidence.clone();
            if variant == 0 {
                bad[1] = None;
            } else {
                let exact = bad[1].as_mut().unwrap();
                let surface = exact.surfaces.last_mut().unwrap();
                match variant {
                    1 => surface.asset_identity.0 += 1,
                    2 => surface.identity.map_id += 1,
                    3 => surface.identity.polygon += 1,
                    4 => surface.height += 0.5,
                    5 => surface.kind = crate::detour::SurfaceKind::Water,
                    6 => exact.probes.last_mut().unwrap()[2] += 0.1,
                    7 => {
                        exact.surfaces.pop();
                    }
                    8 => exact.surfaces[0].height += 0.25,
                    _ => unreachable!(),
                }
            }
            assert!(
                fallback(&bad).is_none(),
                "invalid evidence variant {variant}"
            );
        }
        assert!(
            controller
                .checked_connector_support_fallback(
                    request,
                    &segments,
                    &evidence,
                    &|| true,
                    &|_, _| true
                )
                .is_none()
        );
        assert!(
            controller
                .checked_connector_support_fallback(
                    request,
                    &segments,
                    &evidence,
                    &|| false,
                    &|_, _| false
                )
                .is_none()
        );
        // Exact same WMO support samples but a changed feet segment are not
        // authority. The replay will not accept altered endpoints.
        let mut altered = segments.clone();
        altered[0].1.z += 0.1;
        assert!(
            controller
                .checked_connector_support_fallback(
                    request,
                    &altered,
                    &evidence,
                    &|| false,
                    &|_, _| true
                )
                .is_none()
        );
    }

    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn recorded_cave_internal_exact_retained_witness_diagnostic() {
        use std::collections::BTreeMap;
        use std::sync::{Arc, Mutex};
        use tracing::{
            Event, Metadata, Subscriber,
            field::{Field, Visit},
            span::{Attributes, Id, Record},
        };
        #[derive(Default)]
        struct TraceFields(BTreeMap<String, String>);
        impl Visit for TraceFields {
            fn record_str(&mut self, field: &Field, value: &str) {
                self.0.insert(field.name().into(), value.into());
            }
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                self.0.insert(field.name().into(), format!("{value:?}"));
            }
        }
        type Summary = BTreeMap<String, (usize, BTreeMap<String, String>)>;
        struct Collector(Arc<Mutex<Summary>>);
        impl Subscriber for Collector {
            fn enabled(&self, metadata: &Metadata<'_>) -> bool {
                metadata.fields().field("connector_failure").is_some()
                    || metadata.fields().field("proven").is_some()
            }
            fn new_span(&self, _: &Attributes<'_>) -> Id {
                Id::from_u64(1)
            }
            fn record(&self, _: &Id, _: &Record<'_>) {}
            fn record_follows_from(&self, _: &Id, _: &Id) {}
            fn enter(&self, _: &Id) {}
            fn exit(&self, _: &Id) {}
            fn event(&self, event: &Event<'_>) {
                let mut fields = TraceFields::default();
                event.record(&mut fields);
                let reason = fields
                    .0
                    .get("connector_failure")
                    .cloned()
                    .unwrap_or_else(|| "search_summary".into());
                let reason = if let Some(geometry) = fields.0.get("geometry_failure") {
                    format!("{reason}:{geometry}")
                } else {
                    reason
                };
                let mut summary = self.0.lock().unwrap();
                let reason = if reason == "proof_positive_step" && summary.len() < 24 {
                    format!(
                        "{reason}: {}",
                        fields.0.get("next").map(String::as_str).unwrap_or("?")
                    )
                } else {
                    reason
                };
                let entry = summary.entry(reason).or_insert((0, fields.0));
                entry.0 += 1;
            }
        }
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = lookahead_asset_controller(&root).with_maximum_step(0.7);
        let start = WorldPosition {
            map: 0,
            point: Vec3::new(-6470.0537, 351.01093, 378.36942),
            orientation: -0.64916605,
        };
        // Actual engine SearchArea terminal, not an intermediate injected goal.
        let destination = Vec3::new(-6508.82, 300.758, 370.446);
        let request = GroundStaticJoinRequest {
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
            current: start,
            destination,
            maximum_step: 0.7,
            acceptable_range: 18.,
            use_3d_arrival: true,
        };
        let recorded_identity = 3_195_654_404_803_828_829_u64;
        let mut retained = None;
        for profile in OrdinaryRouteCandidate::candidates(start, destination, 0.7) {
            let Ok(base) =
                controller.plan_ordinary_route_candidate(start, destination, profile, &|| false)
            else {
                continue;
            };
            let identity = base.rejection_identity();
            let (_, blocked) =
                controller.preview_ground_bypass_candidate(&base, request, false, &|| false);
            if identity["identity"].as_u64() == Some(recorded_identity) {
                eprintln!("matched profile {profile:?}, identity {identity}");
                retained = blocked;
                break;
            }
        }
        let blocked = retained.expect("exact captured ordinary plan identity and witness");
        assert_eq!(
            blocked.failure.segment,
            Some((start, Vec3::new(-6470.487, 350.46115, 378.36984)))
        );
        let summary = Arc::new(Mutex::new(Summary::new()));
        let candidate = tracing::subscriber::with_default(Collector(summary.clone()), || {
            controller.plan_local_bypass_admitted(
                &blocked,
                &|| false,
                |_, _| true,
                |_| true,
                |_| true,
            )
        })
        .unwrap();
        for (stage, (count, example)) in summary.lock().unwrap().iter() {
            eprintln!("CAVE {stage} count={count} example={example:?}");
        }
        eprintln!(
            "CAVE final candidate {:?}",
            candidate.as_ref().map(|c| c.plan.rejection_identity())
        );
        let candidate =
            candidate.expect("exact captured cave blocker must admit a proved alternative");
        assert_eq!(candidate.plan.destination, destination);
        assert!(candidate.plan.integrity_issue().is_none());
        assert!(candidate.plan.connector_prefix_len > 2);
        let horizon = controller
            .checked_ground_horizon(&candidate.plan, request, &|| false, |_, _| true)
            .expect("same captured candidate admits strict executable horizon");
        assert_eq!(horizon.segment.destination, destination);
        assert!(
            horizon
                .segment
                .measurements(start)
                .unwrap()
                .planned_polyline
                .three_d_yards
                <= 10.
        );
    }

    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn recorded_ordinary_bypass_retains_exact_witness_and_proven_prefix() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = lookahead_asset_controller(&root).with_maximum_step(0.7);
        let start = WorldPosition {
            map: 0,
            point: Vec3::new(-6058.8237, 387.78418, 392.76105),
            orientation: 0.14197324,
        };
        let destination = Vec3::new(-6363., 567.085, 385.851);
        let request = GroundStaticJoinRequest {
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
            current: start,
            destination,
            maximum_step: 0.7,
            acceptable_range: 5.,
            use_3d_arrival: true,
        };
        let base = controller
            .plan_route_cancellable(start, destination, &|| false)
            .unwrap();
        let (preview, blocked) =
            controller.preview_ground_bypass_candidate(&base, request, false, &|| false);
        let failure = preview.unwrap_err();
        assert!(failure.static_obstruction);
        assert!(failure.measurement.unwrap().checked_arc_yards >= LOCAL_CONNECTOR_CELL);
        let blocked = blocked.expect("exact retained ordinary route and witness");
        assert_eq!(blocked.base.points(), base.points());
        assert_eq!(blocked.failure.blocked_segment(), failure.blocked_segment());
        assert!(matches!(
            controller.plan_local_bypass(&blocked, &|| true, |_, _| true, |_| true),
            Err(NavigationError::RoutePlanningCancelled)
        ));
        assert!(
            controller
                .isolated_probe(0.7)
                .plan_local_bypass(&blocked, &|| false, |_, _| true, |_| true)
                .unwrap()
                .is_none(),
            "another cursor/controller cannot adopt witness"
        );
        assert!(
            controller
                .plan_local_bypass(&blocked, &|| false, |_, _| true, |_| false)
                .unwrap()
                .is_none(),
            "engine route risk denial remains authoritative"
        );
        let bypass = controller
            .plan_local_bypass(&blocked, &|| false, |_, _| true, |_| true)
            .unwrap()
            .expect("bounded proved prefix or bypass");
        assert_eq!(bypass.plan.destination, destination);
        assert!(bypass.plan.integrity_issue().is_none());
        assert!(
            bypass.plan.requires_replan_at_end(),
            "known downstream obstruction should preserve positive prefix instead of rejecting distant goal"
        );
        controller.install_route(bypass.plan, start.point);
        let mut pose = start;
        for _ in 0..32 {
            if controller.local_connector_end_reached(pose, destination) {
                break;
            }
            let next = controller
                .next_step_with_3d_arrival(pose, destination, 5., LocomotionMode::Ground, true)
                .unwrap()
                .expect("checked prefix step, not arrival")
                .next;
            assert!(controller.positively_checked_ground_step(pose, next));
            joined_replay_advance_pose(&mut pose, next);
        }
        assert!(controller.local_connector_end_reached(pose, destination));
        assert!(pose.point.distance(start.point) >= LOCAL_CONNECTOR_CELL);
        assert!(pose.point.distance(destination) > 5.);
        // Warm the original route preview caches; a bounded rolling preview
        // can yield on budget, never silently authorize an unchecked step.
        controller.install_route(base.clone(), start.point);
        let mut rolling = None;
        for _ in 0..4 {
            let (preview, proof) = controller.preview_current_ground_prefix_for_rolling(request);
            if preview
                .as_ref()
                .is_err_and(|failure| failure.static_obstruction)
            {
                rolling = proof;
                break;
            }
        }
        let proof = rolling.expect("positive first step before actual downstream blockage");
        let step = controller
            .next_step_with_3d_arrival(start, destination, 5., LocomotionMode::Ground, true)
            .unwrap()
            .unwrap();
        assert!(controller.rolling_ground_step_matches(
            &proof,
            request.context,
            start,
            destination,
            step.next
        ));
        // The installed route was proved clear. A later exact step record
        // can be separating; that cannot authorize ordinary rolling motion.
        {
            let mut geometry = lock_recover(&controller.geometry);
            geometry.as_mut().unwrap().static_clearance = Some(StaticClearance::Separating);
        }
        assert!(controller.positively_checked_ground_step(start, step.next));
        assert!(!controller.strictly_clear_ground_step(start, step.next));
        assert!(!controller.rolling_ground_step_matches(
            &proof,
            request.context,
            start,
            destination,
            step.next,
        ));
        {
            let mut geometry = lock_recover(&controller.geometry);
            geometry.as_mut().unwrap().static_clearance = Some(StaticClearance::Clear);
        }

        assert!(!controller.rolling_ground_step_matches(
            &proof,
            request.context,
            start,
            destination,
            Vec3 {
                x: step.next.x + 0.1,
                ..step.next
            }
        ));
        controller.install_route(base, start.point);
        assert!(
            !controller.rolling_ground_step_matches(
                &proof,
                request.context,
                start,
                destination,
                step.next
            ),
            "new revision invalidates rolling proof"
        );
    }

    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn recorded_anvilmar_local_connector_replays() {
        let table_goal = Vec3::new(-6222.47, 688.973, 385.002);
        let stairs_goal = Vec3::new(-6363., 567.085, 385.851);
        let southern_goal = Vec3::new(-6216.53, 339.002, 383.454);
        let alternate_goal = Vec3::new(-6371.13, 571.816, 385.827);
        let cases = [
            RecordedConnectorCase::default_settings(
                "table first",
                Vec3::new(-6063.0444, 387.1657, 392.7627),
                table_goal,
                0.,
            ),
            RecordedConnectorCase::default_settings(
                "table second",
                Vec3::new(-6063.081, 387.1254, 392.76273),
                table_goal,
                -2.30607,
            ),
            RecordedConnectorCase {
                label: "3.2 yd initial",
                start: Vec3::new(-6058.8237, 387.78418, 392.76105),
                destination: stairs_goal,
                orientation: 0.14197324,
                maximum_step: 0.7,
                arrival_range: 5.,
            },
            RecordedConnectorCase {
                label: "3.2 yd rejected",
                start: Vec3::new(-6061.7476, 386.4488, 392.7627),
                destination: stairs_goal,
                orientation: -2.7130735,
                maximum_step: 0.7055324,
                arrival_range: 5.,
            },
            RecordedConnectorCase::default_settings(
                "south start 1",
                Vec3::new(-6059.902, 383.2635, 392.7629),
                southern_goal,
                0.,
            ),
            RecordedConnectorCase::default_settings(
                "south start 2",
                Vec3::new(-6059.943, 378.8471, 392.7635),
                southern_goal,
                0.,
            ),
            RecordedConnectorCase::default_settings(
                "south start 3",
                Vec3::new(-6058.813, 388.0586, 392.7617),
                southern_goal,
                0.,
            ),
            RecordedConnectorCase::default_settings(
                "south start 4",
                Vec3::new(-6058.7124, 381.50684, 392.76282),
                southern_goal,
                0.,
            ),
            RecordedConnectorCase::default_settings(
                "south start 5",
                Vec3::new(-6058.5635, 389.20706, 392.7614),
                Vec3::new(-6236.74, 331.113, 382.911),
                0.,
            ),
            // Additional distinct outward starts from the recorded run.
            RecordedConnectorCase::default_settings(
                "recorded outward 13639",
                Vec3::new(-6063.933, 387.5259, 392.7627),
                Vec3::new(-6_235.87, 152.989, 428.399),
                -1.9832267,
            ),
            RecordedConnectorCase::default_settings(
                "recorded outward 13748",
                Vec3::new(-6062.9727, 387.24527, 392.7627),
                stairs_goal,
                -2.306954,
            ),
            RecordedConnectorCase::default_settings(
                "recorded outward 13856",
                Vec3::new(-6061.1616, 386.71643, 392.7611),
                stairs_goal,
                5.2039847,
            ),
            RecordedConnectorCase::default_settings(
                "recorded outward 13917",
                Vec3::new(-6061.5767, 385.28485, 392.76276),
                alternate_goal,
                -3.041147,
            ),
            RecordedConnectorCase::default_settings(
                "recorded outward 14016",
                Vec3::new(-6060.9297, 385.0982, 392.76276),
                southern_goal,
                -3.101_755,
            ),
            RecordedConnectorCase::default_settings(
                "recorded outward 14079",
                Vec3::new(-6063.8022, 387.7585, 392.7627),
                stairs_goal,
                -1.991444,
            ),
        ];
        replay_anvilmar_connectors(&cases);
    }

    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn recorded_anvilmar_outward_14016_reaches_exit() {
        replay_anvilmar_connectors(&[RecordedConnectorCase::default_settings(
            "recorded outward 14016",
            Vec3::new(-6060.9297, 385.0982, 392.76276),
            Vec3::new(-6216.53, 339.002, 383.454),
            -3.101_755,
        )]);
    }

    fn replay_anvilmar_connectors(cases: &[RecordedConnectorCase]) {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = lookahead_asset_controller(&root);
        let mut failures = Vec::new();
        for case in cases {
            let (label, start, destination) = (case.label, case.start, case.destination);
            let mut request = GroundStaticJoinRequest {
                context: GroundPreviewContext {
                    stamp: ValidityStamp::default(),
                    character: 1,
                },
                current: WorldPosition {
                    map: 0,
                    point: start,
                    orientation: case.orientation,
                },
                destination,
                maximum_step: case.maximum_step,
                acceptable_range: case.arrival_range,
                use_3d_arrival: true,
            };
            let probe = controller.isolated_probe(request.maximum_step);
            let deadline = Instant::now() + Duration::from_secs(35);
            let cancelled = || Instant::now() >= deadline;
            let mut recovered = 0;
            let mut furthest = 0.;
            let mut replans = 0;
            let mut outcome = "step_cap";
            let mut original_block = None::<(WorldPosition, Vec3)>;
            let mut crossed_original = false;
            let mut completed_prefixes = Vec::<Vec3>::new();
            let mut last_connector_origin = None::<Vec3>;
            let install_connector = |request: GroundStaticJoinRequest, recovered: &mut usize| {
                let at = Instant::now();
                let plan = probe.plan_local_connector(request, &cancelled, &|| false, |_, _| true);
                eprintln!(
                    "{label}: connector at {:?} result {:?} elapsed_ms={}",
                    request.current.point,
                    plan.as_ref()
                        .map(|p| (p.points.len(), p.replan_at_end, p.points.last())),
                    at.elapsed().as_millis()
                );
                let Some(plan) = plan else {
                    return false;
                };
                assert_eq!(plan.destination, destination);
                assert!(plan.integrity_issue().is_none());
                *recovered += 1;
                probe.install_route(plan, request.current.point);
                true
            };
            for _ in 0..260 {
                if cancelled() {
                    outcome = "replay_budget";
                    break;
                }
                if probe.local_connector_end_reached(request.current, destination) {
                    if completed_prefixes
                        .iter()
                        .any(|point| point.distance(request.current.point) <= 0.5)
                    {
                        outcome = "repeated_connector_endpoint";
                        break;
                    }
                    completed_prefixes.push(request.current.point);
                    probe.clear_route();
                    replans += 1;
                }
                if !probe.route_is_ready(request.current, destination) {
                    let Ok(base) =
                        probe.plan_route_cancellable(request.current, destination, &cancelled)
                    else {
                        outcome = "base_failure";
                        break;
                    };
                    probe.install_route(base, request.current.point);
                }
                if let Err(failure) = probe.preview_current_ground_prefix(
                    request.current,
                    destination,
                    request.maximum_step,
                    request.acceptable_range,
                    request.use_3d_arrival,
                ) && failure.static_obstruction
                {
                    if original_block.is_none() {
                        original_block = failure.segment;
                    }
                    if last_connector_origin.is_some_and(|point| {
                        point.distance(request.current.point) <= LOCAL_CONNECTOR_END_RANGE
                    }) {
                        outcome = "repeated_connector_origin";
                        break;
                    }
                    last_connector_origin = Some(request.current.point);
                    if !install_connector(request, &mut recovered) {
                        outcome = "connector_failure";
                        break;
                    }
                }
                match probe.next_step_with_3d_arrival(
                    request.current,
                    destination,
                    request.acceptable_range,
                    LocomotionMode::Ground,
                    request.use_3d_arrival,
                ) {
                    Ok(Some(step))
                        if probe.positively_checked_ground_step(request.current, step.next) =>
                    {
                        joined_replay_advance_pose(&mut request.current, step.next);
                        furthest = f32::max(furthest, request.current.point.distance(start));
                        if let Some((from, to)) = original_block {
                            let dx = to.x - from.point.x;
                            let dy = to.y - from.point.y;
                            let length = dx.hypot(dy);
                            if length > 0.001 {
                                let signed = ((request.current.point.x - to.x) * dx
                                    + (request.current.point.y - to.y) * dy)
                                    / length;
                                crossed_original |=
                                    signed >= 1.5 && request.current.point.distance(to) >= 2.;
                            }
                        }
                        // This verifies local exit progress and crossing the
                        // original witness, not distant server-confirmed quest arrival.
                        if furthest >= 32. && (original_block.is_none() || crossed_original) {
                            outcome = "exit_progress";
                            break;
                        }
                    }
                    // A rolling preview can be budget-partial. Replay the
                    // actual confirmed static rejection through the same
                    // connector API once at that exact new origin; do not
                    // interpret a failed step as movement or collision proof.
                    Err(NavigationError::LocalGeometryBlocked)
                        if probe.local_geometry_failure(request.current)
                            == Some(LocalGeometryFailureKind::StaticObstruction) =>
                    {
                        if original_block.is_none() {
                            original_block =
                                probe.current_static_obstruction_segment(request.current);
                        }
                        if last_connector_origin.is_some_and(|point| {
                            point.distance(request.current.point) <= LOCAL_CONNECTOR_END_RANGE
                        }) {
                            outcome = "repeated_connector_origin";
                            break;
                        }
                        last_connector_origin = Some(request.current.point);
                        if !install_connector(request, &mut recovered) {
                            outcome = "connector_after_step_failure";
                            break;
                        }
                    }
                    Ok(Some(_)) => {
                        outcome = "not_positive";
                        break;
                    }
                    Ok(None) => {
                        outcome = "step_free";
                        break;
                    }
                    Err(error) => {
                        eprintln!(
                            "{label}: step failure {error:?} at {:?}; kind={:?}; geometry={:?}",
                            request.current.point,
                            probe.local_geometry_failure(request.current),
                            probe.geometry_snapshot(),
                        );
                        outcome = "step_failure";
                        break;
                    }
                }
            }
            eprintln!(
                "{label}: {outcome} recovered={recovered} replans={replans} displacement={furthest} crossed_witness={crossed_original} current={:?}",
                request.current.point
            );
            if outcome != "exit_progress" {
                failures.push((label, outcome, furthest, request.current.point));
            }
        }
        assert!(failures.is_empty(), "indoor replay failed: {failures:?}");
    }

    #[test]
    #[ignore = "requires deployed extracted MMAP, VMAP and terrain assets"]
    fn local_connector_missing_vmap_and_unsafe_grade_fail_closed() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = lookahead_asset_controller(&root);
        let request = GroundStaticJoinRequest {
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
            current: WorldPosition {
                map: 0,
                point: Vec3::new(-6081.026, 396.05124, 393.8244),
                orientation: 0.,
            },
            destination: Vec3::new(-6081.0464, 396.29227, 394.41238),
            maximum_step: 0.7,
            acceptable_range: 0.05,
            use_3d_arrival: true,
        };
        // Same captured steep detail transition used by the existing Detour
        // grade regression. A connector must not turn it into a valid route.
        assert!(
            controller
                .plan_local_connector(request, &|| false, &|| false, |_, _| true)
                .is_none()
        );
        struct EmptyVmap(std::path::PathBuf);
        impl Drop for EmptyVmap {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir(&self.0);
            }
        }
        let empty = EmptyVmap(std::env::temp_dir().join(format!(
                "wow-connector-empty-vmap-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            )));
        std::fs::create_dir(&empty.0).unwrap();
        let missing = MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            &empty.0,
        )
        .unwrap();
        let table = GroundStaticJoinRequest {
            current: WorldPosition {
                point: Vec3::new(-6063.0444, 387.1657, 392.7627),
                ..request.current
            },
            destination: Vec3::new(-6222.47, 688.973, 385.002),
            ..request
        };
        assert!(
            missing
                .plan_local_connector(table, &|| false, &|| false, |_, _| true)
                .is_none()
        );
    }

    #[test]
    fn anvilmar_table_obstruction_finds_short_recovery_step_with_deployed_assets() {
        let base = std::path::Path::new("/Volumes/SSD/WoWDev/azeroth-server/data");
        if !base.join("maps").exists()
            || !base.join("mmaps").exists()
            || !base.join("vmaps").exists()
        {
            return;
        }
        let controller = MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(base.join("maps")).unwrap(),
            base.join("mmaps"),
            base.join("vmaps"),
        )
        .unwrap();
        let start = WorldPosition {
            map: 0,
            point: Vec3::new(-6063.081, 387.1254, 392.76273),
            orientation: -2.30607,
        };
        let dest = Vec3::new(-6222.47, 688.973, 385.002);
        let heading = (dest.y - start.point.y).atan2(dest.x - start.point.x);
        let recovery = controller
            .plan_short_obstruction_recovery(start, heading, &|| false, |_, _| true)
            .expect("short recovery planning should succeed");
        let (goal, plan) = recovery.expect("expected a valid sidestep away from the table");
        assert!(plan.points().len() >= 2);
        let moved = (goal.x - start.point.x).hypot(goal.y - start.point.y);
        assert!(
            (0.15..=1.35).contains(&moved),
            "unexpected sidestep distance {moved}"
        );
    }

    #[test]
    fn quest_218_step_zero_keeps_mmap_surface_within_floor_match_band() {
        let base = std::path::Path::new("/Volumes/SSD/WoWDev/azeroth-server/data");
        if !base.join("maps").exists()
            || !base.join("mmaps").exists()
            || !base.join("vmaps").exists()
        {
            return;
        }
        let controller = MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(base.join("maps")).unwrap(),
            base.join("mmaps"),
            base.join("vmaps"),
        )
        .unwrap();
        let start = WorldPosition {
            map: 0,
            point: Vec3::new(-6487.158, 486.10315, 387.69955),
            orientation: 2.0313385,
        };
        let dest = Vec3::new(-6508.82, 300.758, 370.446);
        let plan = controller
            .plan_route_cancellable(start, dest, &|| false)
            .expect("route should plan cleanly");
        let probe = controller.isolated_probe(0.7);
        probe.install_route(plan.clone(), start.point);
        let step = probe
            .next_step(start, plan.destination, 2.0, LocomotionMode::Ground)
            .expect("step 0 should not fail with a fake terrain snap")
            .expect("expected a grounded step");
        assert!(
            (step.next.z - start.point.z).abs() <= crate::vmap::FLOOR_MATCH_YARDS,
            "unexpected vertical jump from {} to {}",
            start.point.z,
            step.next.z
        );
    }
}
