use std::time::{Duration, Instant};

use super::{cache::LocalSurfaceSample, surface::SurfaceObservation};
use crate::vmap::StaticClearance;
use wow_domain::{Vec3, WorldPosition};

/// A bounded snapshot of navmesh evidence along a short local movement segment.
/// Missing geometry is unknown and therefore cannot authorize movement.
#[derive(Clone, Debug)]
pub struct LocalGeometrySample {
    sampled_at: Instant,
    pub points: Vec<LocalSurfaceSample>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalRouteAssessment {
    Clear,
    Blocked,
    UnsafeDrop,
    Unknown,
    Stale,
}

impl LocalGeometrySample {
    pub(super) fn new(sampled_at: Instant, points: Vec<LocalSurfaceSample>) -> Self {
        Self { sampled_at, points }
    }

    /// Only fresh, complete samples with bounded floor changes authorize a step.
    pub fn assess(
        &self,
        now: Instant,
        max_age: Duration,
        max_drop_yards: f32,
    ) -> LocalRouteAssessment {
        if now.saturating_duration_since(self.sampled_at) > max_age {
            return LocalRouteAssessment::Stale;
        }
        if !max_drop_yards.is_finite()
            || max_drop_yards < 0.0
            || self.points.is_empty()
            || self.points.iter().any(|point| !point.available)
        {
            return LocalRouteAssessment::Unknown;
        }
        if self.points.iter().any(|point| point.height.is_none()) {
            return LocalRouteAssessment::Blocked;
        }
        if self
            .points
            .iter()
            .any(|point| point.height.is_some_and(|height| !height.is_finite()))
        {
            return LocalRouteAssessment::Unknown;
        }
        let discontinuity = |a: &LocalSurfaceSample, b: &LocalSurfaceSample| {
            a.height
                .zip(b.height)
                .is_some_and(|(a, b)| (a - b).abs() > max_drop_yards)
        };
        // Denser probes must not weaken the previous start/midpoint/end
        // discontinuity check while detecting smaller intervening gaps.
        let middle = &self.points[self.points.len() / 2];
        if self
            .points
            .windows(2)
            .any(|pair| discontinuity(&pair[0], &pair[1]))
            || discontinuity(&self.points[0], middle)
            || discontinuity(middle, &self.points[self.points.len() - 1])
        {
            return LocalRouteAssessment::UnsafeDrop;
        }
        LocalRouteAssessment::Clear
    }
}

/// Advisory polar fan. Like the compact segment sensor, this only observes
/// static navmesh support; it is not a route search or a movement authority.
// Keep the original 2-yard radial and 10-degree angular sampling.
pub const VISION_COLUMNS: usize = 18;
pub const VISION_ROWS: usize = 20;
pub const VISION_RANGE_YARDS: f32 = 40.0;
pub const VISION_FOV_DEGREES: f32 = 180.0;
pub const VISION_PROBE_COUNT: usize = 1 + VISION_ROWS * VISION_COLUMNS;
// Only the original ten-yard near field may affect local obstruction/drop
// decisions. The farther cells are advisory preview and an opening tie-break.
const NEAR_VISION_ROWS: usize = 5;
pub(crate) const VISION_COLLISION_ROWS: usize = NEAR_VISION_ROWS;
pub const VISION_UPDATE_INTERVAL: Duration = Duration::from_millis(200);
pub const VISION_MAX_AGE: Duration = Duration::from_secs(1);
pub const VISION_MAX_ORIGIN_DELTA: f32 = 3.0;
pub const VISION_MAX_FACING_DELTA: f32 = std::f32::consts::PI / 6.0;
pub(crate) const VISION_ORIGIN_GROUND_TOLERANCE: f32 = 1.0;
const SAME_FLOOR_TOLERANCE: f32 = 1.0;
const AMBIGUOUS_SCORE_MARGIN: f32 = 0.75;
const OPENING_ROWS: usize = 3;
const ROUTE_ASSESSMENT_WAYPOINTS: usize = 128;
const CELL_DEPTH: f32 = VISION_RANGE_YARDS / VISION_ROWS as f32;
const CENTER_COLUMNS: std::ops::RangeInclusive<usize> = VISION_COLUMNS / 2 - 1..=VISION_COLUMNS / 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VisionCell {
    Clear,
    Blocked,
    UnsafeDrop,
    Unknown,
    /// Beyond the first non-clear observation along this radial column.
    Occluded,
}

/// Advisory support observed near the planned route prefix. Counts refer to
/// existing polar cells, not exact segment probes or physical collision tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct RouteVisionEvidence {
    pub supported: usize,
    pub blocked: usize,
    pub unsafe_elevation: usize,
    pub unknown: usize,
    pub static_clear: usize,
    pub static_blocked: usize,
}

impl RouteVisionEvidence {
    fn sample_count(self) -> usize {
        self.supported + self.blocked + self.unsafe_elevation + self.unknown
    }

    /// Nearby adverse support or static collision evidence. It remains an
    /// advisory sample, not an execution check on the candidate itself.
    pub fn has_adverse_support(self) -> bool {
        self.blocked > 0 || self.unsafe_elevation > 0 || self.static_blocked > 0
    }

    /// Compare equally long observed prefixes only. Unknown evidence is not
    /// blockage. Prefer strictly more support without increasing either kind
    /// of adverse evidence. Ties retain the original validated candidate.
    pub fn preference_over(self, baseline: Self) -> bool {
        self.sample_count() >= OPENING_ROWS
            && self.sample_count() == baseline.sample_count()
            && self.supported >= baseline.supported
            && (self.supported > baseline.supported
                || self.static_clear > baseline.static_clear
                || self.static_blocked < baseline.static_blocked)
            && self.blocked <= baseline.blocked
            && self.unsafe_elevation <= baseline.unsafe_elevation
            && self.static_blocked <= baseline.static_blocked
    }
}

#[derive(Clone, Debug)]
pub struct LocalVisionFrame {
    /// Selected MMAP reference plane, kept separate from actual body pose.
    pub surface_anchor_z: Option<f32>,
    /// Distinguishes missing/ambiguous surface, offset, and independent support.
    pub origin_support: VisionOriginSupport,
    pub origin: WorldPosition,
    pub facing: f32,
    pub sampled_at: Instant,
    pub cells: [[VisionCell; VISION_COLUMNS]; VISION_ROWS],
    pub ground_heights: [[Option<f32>; VISION_COLUMNS]; VISION_ROWS],
    /// Independent swept static-body evidence for near-field observations.
    pub static_clearance: [[StaticClearance; VISION_COLUMNS]; VISION_ROWS],
    pub center_clearance_yards: f32,
    pub left_clearance_yards: f32,
    pub right_clearance_yards: f32,
    pub drop_ahead: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VisionOriginSupport {
    MissingOrAmbiguous,
    OffsetUnverified,
    Navmesh,
    VerifiedContact,
}

impl LocalVisionFrame {
    /// Missing or occluded samples limit indicated clearance, but do not
    /// count as confirmed obstacles. Only near-center evidence is actionable.
    pub fn verified_center_blocked(&self) -> bool {
        CENTER_COLUMNS.clone().any(|column| {
            self.cells[0][column] == VisionCell::Blocked
                || self.static_clearance[0][column] == StaticClearance::Blocked
                || (self.cells[0][column] == VisionCell::Clear
                    && (self.cells[1][column] == VisionCell::Blocked
                        || self.static_clearance[1][column] == StaticClearance::Blocked))
        })
    }

    /// Offer one modest side waypoint as a planner input when the near
    /// center is blocked. Require adjacent rays with contiguous known clear
    /// same-floor samples; a single narrow gap or a missing height is not an
    /// opening. The caller still needs a fresh frame and full route checks.
    pub fn preferred_opening(&self) -> Option<Vec3> {
        self.verified_center_blocked()
            .then(|| self.ranked_openings().into_iter().next())
            .flatten()
    }

    /// Rank at most four existing side openings. These are planner hints,
    /// never authorized steps. Near support dominates distant preview.
    pub fn ranked_openings(&self) -> Vec<Vec3> {
        self.rank_openings(false)
    }

    /// Stronger recovery hints require independent static clearance for
    /// each supporting ray through the opening. Unknown remains unknown.
    /// These are still planner inputs, not direct movement authority.
    pub fn ranked_verified_openings(&self) -> Vec<Vec3> {
        self.rank_openings(true)
    }

    fn rank_openings(&self, require_static: bool) -> Vec<Vec3> {
        if self.drop_ahead {
            return Vec::new();
        }
        let Some(points) = local_vision_points(self.origin, self.facing) else {
            return Vec::new();
        };
        let same_floor_through_opening = |column: usize| {
            (0..OPENING_ROWS).all(|row| {
                self.cells[row][column] == VisionCell::Clear
                    && (if require_static {
                        self.static_clearance[row][column] == StaticClearance::Clear
                    } else {
                        self.static_clearance[row][column] != StaticClearance::Blocked
                    })
                    && self.ground_heights[row][column].is_some_and(|height| {
                        height.is_finite()
                            && if self.origin_support == VisionOriginSupport::VerifiedContact {
                                self.surface_anchor_z.is_some_and(|anchor| {
                                    (height - anchor).abs() <= SAME_FLOOR_TOLERANCE
                                })
                            } else {
                                (height - self.origin.point.z).abs() <= SAME_FLOOR_TOLERANCE
                            }
                    })
            })
        };
        // Rank the guaranteed clear width/depth before the angle, with a
        // deterministic tie. A side waypoint is at least 25 degrees off the
        // center and at the third (five-yard) cell center.
        let center = VISION_COLUMNS / 2;
        let mut candidates: Vec<_> = [center - 3, center + 2, center - 4, center + 3]
            .into_iter()
            .filter_map(|column| {
                let left = column - 1;
                let right = column + 1;
                let clear_width = [left, column, right]
                    .into_iter()
                    .filter(|&adjacent| same_floor_through_opening(adjacent))
                    .count();
                if clear_width < 2 || !same_floor_through_opening(column) {
                    return None;
                }
                let depth = self
                    .cells
                    .iter()
                    .take_while(|row| row[column] == VisionCell::Clear)
                    .count();
                Some((column, clear_width, depth.min(NEAR_VISION_ROWS), depth))
            })
            .collect();
        candidates.sort_by_key(|&(column, width, near_depth, preview_depth)| {
            // Preserve near-field width/depth first. Far preview can only
            // break ties between equally supported near openings.
            std::cmp::Reverse((
                width,
                near_depth,
                preview_depth,
                usize::MAX - (column * 2 + 1).abs_diff(VISION_COLUMNS),
                column,
            ))
        });
        candidates
            .into_iter()
            .filter_map(|(column, _, _, _)| {
                let row = OPENING_ROWS - 1;
                let point = points[1 + row * VISION_COLUMNS + column];
                Some(Vec3::new(
                    point[0],
                    point[1],
                    self.ground_heights[row][column]?,
                ))
            })
            .collect()
    }

    /// Compare existing near-field observations with a bounded route prefix.
    /// Inspect the original fan cells at five fixed distances along the path;
    /// there is no additional tile load or scan. Samples outside the fan,
    /// repeated cells and incompatible heights are unknown, not obstacles.
    /// Callers must still validate all candidate routes and executed steps.
    pub fn assess_route(
        &self,
        now: Instant,
        current: WorldPosition,
        facing: f32,
        points: &[Vec3],
    ) -> Option<RouteVisionEvidence> {
        if !self.is_fresh(now, current, facing) {
            return None;
        }
        let mut evidence = RouteVisionEvidence::default();
        let mut visited = [[false; VISION_COLUMNS]; NEAR_VISION_ROWS];
        let mut start = current.point;
        let mut offset = CELL_DEPTH / 2.0;
        // Do not walk arbitrarily long candidate point lists. If the prefix
        // ends before three comparable samples, it cannot change ranking.
        for &end in points.iter().take(ROUTE_ASSESSMENT_WAYPOINTS) {
            if !end.is_finite() {
                return None;
            }
            let mut remaining = start.distance(end);
            if !remaining.is_finite() {
                return None;
            }
            while remaining >= offset && evidence.sample_count() < NEAR_VISION_ROWS {
                let sample = start.step_towards(end, offset);
                let cell = self.near_cell(sample).and_then(|(row, column)| {
                    let already_seen = std::mem::replace(&mut visited[row][column], true);
                    (!already_seen).then_some((row, column))
                });
                if let Some((row, column)) = cell
                    && self.ground_heights[row][column]
                        .is_some_and(|height| (sample.z - height).abs() <= SAME_FLOOR_TOLERANCE)
                {
                    match self.static_clearance[row][column] {
                        StaticClearance::Clear => evidence.static_clear += 1,
                        StaticClearance::Blocked => evidence.static_blocked += 1,
                        StaticClearance::Unknown | StaticClearance::Separating => {}
                    }
                }
                match cell.map(|(row, column)| {
                    (self.cells[row][column], self.ground_heights[row][column])
                }) {
                    Some((VisionCell::Clear, Some(height)))
                        if height.is_finite()
                            && (sample.z - height).abs() <= SAME_FLOOR_TOLERANCE =>
                    {
                        evidence.supported += 1;
                    }
                    // A missing polygon or discontinuity sampled on another
                    // floor is not evidence about this candidate's floor.
                    Some((VisionCell::Blocked, _))
                        if (sample.z - self.origin.point.z).abs() <= SAME_FLOOR_TOLERANCE =>
                    {
                        evidence.blocked += 1;
                    }
                    Some((VisionCell::UnsafeDrop, _))
                        if (sample.z - self.origin.point.z).abs() <= SAME_FLOOR_TOLERANCE =>
                    {
                        evidence.unsafe_elevation += 1;
                    }
                    _ => evidence.unknown += 1,
                }
                start = sample;
                remaining = start.distance(end);
                offset = CELL_DEPTH;
            }
            if evidence.sample_count() == NEAR_VISION_ROWS {
                break;
            }
            offset -= remaining;
            start = end;
        }
        (evidence.sample_count() > 0).then_some(evidence)
    }

    fn near_cell(&self, point: Vec3) -> Option<(usize, usize)> {
        let dx = point.x - self.origin.point.x;
        let dy = point.y - self.origin.point.y;
        let distance = dx.hypot(dy);
        let half_fov = VISION_FOV_DEGREES.to_radians() / 2.0;
        let bearing = (dy.atan2(dx) - self.facing + std::f32::consts::PI)
            .rem_euclid(std::f32::consts::TAU)
            - std::f32::consts::PI;
        if !distance.is_finite()
            || distance <= 0.05
            || distance >= NEAR_VISION_ROWS as f32 * CELL_DEPTH
            || !bearing.is_finite()
            || bearing < -half_fov
            || bearing >= half_fov
        {
            return None;
        }
        let row = (distance / CELL_DEPTH) as usize;
        let column = ((bearing + half_fov) / (2.0 * half_fov) * VISION_COLUMNS as f32) as usize;
        (row < NEAR_VISION_ROWS && column < VISION_COLUMNS).then_some((row, column))
    }

    /// Ground support metrics remain separate from static body clearance.
    pub(crate) fn refresh_support_clearance(&mut self) {
        let clearance = |column: usize| {
            self.cells
                .iter()
                .position(|row| row[column] != VisionCell::Clear)
                .map_or(VISION_RANGE_YARDS, |row| row as f32 * CELL_DEPTH)
        };
        self.center_clearance_yards = CENTER_COLUMNS
            .clone()
            .map(clearance)
            .fold(VISION_RANGE_YARDS, f32::min);
        self.left_clearance_yards = (0..*CENTER_COLUMNS.start())
            .map(clearance)
            .fold(0., f32::max);
        self.right_clearance_yards = (*CENTER_COLUMNS.end() + 1..VISION_COLUMNS)
            .map(clearance)
            .fold(0., f32::max);
    }

    pub fn is_fresh(&self, now: Instant, current: WorldPosition, facing: f32) -> bool {
        let facing_delta = (facing - self.facing + std::f32::consts::PI)
            .rem_euclid(std::f32::consts::TAU)
            - std::f32::consts::PI;
        now >= self.sampled_at
            && now.saturating_duration_since(self.sampled_at) <= VISION_MAX_AGE
            && current.map == self.origin.map
            && current.point.is_finite()
            && self.origin.point.is_finite()
            && current.point.distance(self.origin.point) <= VISION_MAX_ORIGIN_DELTA
            && facing_delta.is_finite()
            && facing_delta.abs() <= VISION_MAX_FACING_DELTA
    }

    /// Input includes an origin grounding observation, then exactly
    /// VISION_ROWS x VISION_COLUMNS fan points. An unverified origin (e.g. airborne, missing tile or
    /// moving transport) invalidates the entire local floor interpretation.
    pub(crate) fn from_observations(
        origin: WorldPosition,
        facing: f32,
        sampled_at: Instant,
        surfaces: &[SurfaceObservation],
        max_floor_delta: f32,
        verified_contact_z: Option<f32>,
    ) -> Option<Self> {
        if !origin.point.is_finite()
            || !facing.is_finite()
            || !max_floor_delta.is_finite()
            || max_floor_delta < 0.0
            || surfaces.len() != VISION_PROBE_COUNT
        {
            return None;
        }
        let mut cells = [[VisionCell::Unknown; VISION_COLUMNS]; VISION_ROWS];
        let mut drop_ahead = false;
        let mut ground_heights = [[None; VISION_COLUMNS]; VISION_ROWS];
        let selected_height = observed_ground_height(&surfaces[0]);
        let (origin_height, origin_support) = match selected_height {
            None => (None, VisionOriginSupport::MissingOrAmbiguous),
            Some(height) if (height - origin.point.z).abs() <= VISION_ORIGIN_GROUND_TOLERANCE => {
                (Some(height), VisionOriginSupport::Navmesh)
            }
            Some(height)
                if verified_contact_z.is_some_and(|contact| {
                    crate::vmap::FloorCache::contact_matches_pose(contact, origin.point)
                        && (height - contact).abs() <= crate::vmap::FLOOR_MATCH_YARDS
                }) =>
            {
                (Some(height), VisionOriginSupport::VerifiedContact)
            }
            Some(_) => (None, VisionOriginSupport::OffsetUnverified),
        };
        if let Some(origin_height) = origin_height {
            for column in 0..VISION_COLUMNS {
                let mut previous = Some(origin_height);
                for row in 0..VISION_ROWS {
                    let surface = &surfaces[1 + row * VISION_COLUMNS + column];
                    let Some(previous_height) = previous else {
                        cells[row][column] = VisionCell::Occluded;
                        continue;
                    };
                    let (cell, next) = if !surface.available {
                        (VisionCell::Unknown, None)
                    } else if let Some(height) = observed_ground_height(surface) {
                        let delta = height - previous_height;
                        if delta.abs() > max_floor_delta {
                            if row < NEAR_VISION_ROWS
                                && CENTER_COLUMNS.contains(&column)
                                && delta < -max_floor_delta
                            {
                                drop_ahead = true;
                            }
                            (VisionCell::UnsafeDrop, None)
                        } else {
                            (VisionCell::Clear, Some(height))
                        }
                    } else if surface.selected.is_some()
                        || surface.truncated
                        || surface.candidate_count > 0
                    {
                        // A corrupt or truncated result cannot prove absence.
                        (VisionCell::Unknown, None)
                    } else {
                        // The tile was available, but has no local walkable
                        // polygon here. This is static support evidence only.
                        (VisionCell::Blocked, None)
                    };
                    cells[row][column] = cell;
                    ground_heights[row][column] = next;
                    previous = next;
                }
            }
        }
        let mut frame = Self {
            surface_anchor_z: origin_height,
            origin_support,
            origin,
            facing,
            sampled_at,
            center_clearance_yards: 0.,
            left_clearance_yards: 0.,
            right_clearance_yards: 0.,
            cells,
            ground_heights,
            static_clearance: [[StaticClearance::Unknown; VISION_COLUMNS]; VISION_ROWS],
            drop_ahead,
        };
        frame.refresh_support_clearance();
        Some(frame)
    }
}

pub(crate) fn observed_ground_height(surface: &SurfaceObservation) -> Option<f32> {
    if !surface.available || surface.truncated {
        return None;
    }
    let candidate = surface.selected_candidate().filter(|candidate| {
        candidate.kind == super::surface::SurfaceKind::Ground && candidate.height.is_finite()
    })?;
    let selected_score = candidate.observation_score_yards?;
    if !selected_score.is_finite()
        || surface.candidates.iter().any(|other| {
            other.identity != candidate.identity
                && other.kind == super::surface::SurfaceKind::Ground
                && other.height.is_finite()
                && (other.height - candidate.height).abs() > SAME_FLOOR_TOLERANCE
                && other.observation_score_yards.is_some_and(|score| {
                    score.is_finite() && (score - selected_score).abs() <= AMBIGUOUS_SCORE_MARGIN
                })
        })
    {
        // Two distinct floors with similarly plausible scores are not a
        // trustworthy opening; the caller must still use the actual route.
        return None;
    }
    Some(candidate.height)
}

/// Origin followed by the center of each radial cell, row-major. All probes
/// stay within the bounded forward fan; no random or unbounded terrain scans.
pub(crate) fn local_vision_points(
    origin: WorldPosition,
    facing: f32,
) -> Option<[[f32; 3]; VISION_PROBE_COUNT]> {
    if !origin.point.is_finite() || !facing.is_finite() {
        return None;
    }
    let origin = [origin.point.x, origin.point.y, origin.point.z];
    Some(std::array::from_fn(|index| {
        if index == 0 {
            return origin;
        }
        let (row, column) = ((index - 1) / VISION_COLUMNS, (index - 1) % VISION_COLUMNS);
        let distance = (row as f32 + 0.5) * CELL_DEPTH;
        let fov = VISION_FOV_DEGREES.to_radians();
        let angle = facing - fov / 2.0 + (column as f32 + 0.5) * fov / VISION_COLUMNS as f32;
        [
            origin[0] + angle.cos() * distance,
            origin[1] + angle.sin() * distance,
            origin[2],
        ]
    }))
}

// Match the connected direct-route planner's local surface sample density.
// This is sampled navmesh support, not an independent obstacle collision test.
pub(crate) const CONNECTED_SURFACE_SAMPLE_YARDS: f32 = 0.25;
pub(super) const MAX_LOCAL_VISION_POINTS: usize = 32;
const MAX_EVEN_LOCAL_INTERVALS: usize = (MAX_LOCAL_VISION_POINTS - 1) & !1;
/// Maximum full three-dimensional step that fits the exact midpoint-preserving
/// probe budget without reducing its density.
pub const MAX_VALIDATED_GROUND_STEP_YARDS: f32 =
    MAX_EVEN_LOCAL_INTERVALS as f32 * CONNECTED_SURFACE_SAMPLE_YARDS;

/// Sample the exact final executed segment, including its midpoint. Refuse
/// steps whose evidence cannot fit the existing bounded local probe budget.
pub(crate) fn local_segment_points(from: Vec3, to: Vec3) -> Option<Vec<[f32; 3]>> {
    if !from.is_finite() || !to.is_finite() {
        return None;
    }
    let distance = from.distance(to);
    if !distance.is_finite() {
        return None;
    }
    let intervals = (distance / CONNECTED_SURFACE_SAMPLE_YARDS).ceil().max(2.);
    if distance > MAX_VALIDATED_GROUND_STEP_YARDS || intervals > MAX_EVEN_LOCAL_INTERVALS as f32 {
        return None;
    }
    // Round up to retain the previous explicit midpoint probe.
    let intervals = intervals as usize;
    let intervals = intervals + intervals % 2;
    if intervals >= MAX_LOCAL_VISION_POINTS {
        return None;
    }
    let points: Vec<_> = (0..=intervals)
        .map(|index| {
            let t = index as f32 / intervals as f32;
            let point = if index == intervals {
                to
            } else {
                Vec3::new(
                    from.x + (to.x - from.x) * t,
                    from.y + (to.y - from.y) * t,
                    from.z + (to.z - from.z) * t,
                )
            };
            [point.x, point.y, point.z]
        })
        .collect();
    points
        .iter()
        .flatten()
        .all(|axis| axis.is_finite())
        .then_some(points)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(heights: &[Option<f32>]) -> LocalGeometrySample {
        LocalGeometrySample::new(
            Instant::now(),
            heights
                .iter()
                .map(|height| LocalSurfaceSample {
                    available: height.is_some(),
                    height: *height,
                    tile: None,
                    polygon: None,
                })
                .collect(),
        )
    }

    fn origin() -> WorldPosition {
        WorldPosition {
            point: Vec3::new(20., -10., 5.),
            map: 1,
            orientation: 0.,
        }
    }

    fn observe(height: Option<f32>, available: bool) -> SurfaceObservation {
        use super::super::surface::{
            SurfaceCandidate, SurfaceIdentity, SurfaceKind, SurfaceReference,
        };
        let identity = SurfaceIdentity {
            map_id: 1,
            tile: [0, 0, 0],
            polygon: 1,
        };
        SurfaceObservation {
            point: [20., -10., 5.],
            available,
            raw_terrain_height: None,
            reference_height: 5.,
            reference_source: SurfaceReference::WorkerPosition,
            previous: None,
            selected: height.map(|_| identity),
            selection_changed: None,
            candidates: height
                .into_iter()
                .map(|height| SurfaceCandidate {
                    identity,
                    height,
                    horizontal_offset_yards: 0.,
                    flags: 1,
                    area: 0,
                    kind: SurfaceKind::Ground,
                    raw_terrain_delta_yards: None,
                    connected_to_route: None,
                    observation_score_yards: Some((height - 5.).abs()),
                })
                .collect(),
            candidate_count: usize::from(height.is_some()),
            truncated: false,
            world_geometry_verified: false,
        }
    }

    fn frame(surfaces: &[SurfaceObservation]) -> LocalVisionFrame {
        LocalVisionFrame::from_observations(origin(), 0., Instant::now(), surfaces, 2.5, None)
            .unwrap()
    }

    fn fan_index(row: usize, column: usize) -> usize {
        1 + row * VISION_COLUMNS + column
    }

    #[test]
    fn independently_supported_mesh_offset_keeps_actual_pose_and_rejects_unknown() {
        let pose = origin();
        let surfaces = vec![observe(Some(pose.point.z + 1.04), true); VISION_PROBE_COUNT];
        let unknown = frame(&surfaces);
        assert_eq!(
            unknown.origin_support,
            VisionOriginSupport::OffsetUnverified
        );
        assert!(unknown.ranked_verified_openings().is_empty());
        let mut supported = LocalVisionFrame::from_observations(
            pose,
            0.,
            Instant::now(),
            &surfaces,
            2.5,
            Some(pose.point.z),
        )
        .unwrap();
        assert_eq!(supported.origin, pose);
        assert_eq!(
            supported.origin_support,
            VisionOriginSupport::VerifiedContact
        );
        assert_eq!(supported.surface_anchor_z, Some(pose.point.z + 1.04));
        assert!(supported.ranked_verified_openings().is_empty());
        supported.static_clearance = [[StaticClearance::Clear; VISION_COLUMNS]; VISION_ROWS];
        assert!(!supported.ranked_verified_openings().is_empty());
        let stacked = vec![observe(Some(pose.point.z + 3.), true); VISION_PROBE_COUNT];
        let rejected = LocalVisionFrame::from_observations(
            pose,
            0.,
            Instant::now(),
            &stacked,
            2.5,
            Some(pose.point.z),
        )
        .unwrap();
        assert_eq!(
            rejected.origin_support,
            VisionOriginSupport::OffsetUnverified
        );
        assert!(rejected.ranked_verified_openings().is_empty());
    }

    #[test]
    fn exact_segment_probes_are_dense_and_bounded() {
        let from = Vec3::new(0., 0., 0.);
        let to = Vec3::new(1.5, 0., 0.);
        let probes = local_segment_points(from, to).unwrap();
        assert_eq!(probes.first(), Some(&[0., 0., 0.]));
        assert_eq!(probes.last(), Some(&[1.5, 0., 0.]));
        assert_eq!(probes[probes.len() / 2], [0.75, 0., 0.]);
        assert!(
            probes
                .windows(2)
                .all(|p| p[1][0] - p[0][0] <= CONNECTED_SURFACE_SAMPLE_YARDS)
        );
        assert!(local_segment_points(from, Vec3::new(40., 0., 0.)).is_none());
        let limit = MAX_VALIDATED_GROUND_STEP_YARDS;
        assert_eq!(limit, 7.5);
        assert_eq!(
            local_segment_points(from, Vec3::new(limit, 0., 0.))
                .unwrap()
                .len(),
            31
        );
        assert!(local_segment_points(from, Vec3::new(limit + 0.01, 0., 0.)).is_none());
        assert!(local_segment_points(from, Vec3::new(f32::NAN, 0., 0.)).is_none());
        // A missing supported surface in any of the exact probes blocks the
        // step even if its start, midpoint and endpoint have support.
        let mut support = vec![Some(0.); probes.len()];
        support[1] = None;
        let mut evidence = sample(&support);
        assert_eq!(
            evidence.assess(Instant::now(), Duration::from_secs(1), 2.5),
            LocalRouteAssessment::Unknown
        );
        // Loaded tile with no supported polygon is known blocked, distinct
        // from an unavailable tile and never counted as clearance.
        evidence.points[1].available = true;
        assert_eq!(
            evidence.assess(Instant::now(), Duration::from_secs(1), 2.5),
            LocalRouteAssessment::Blocked
        );
        support[1] = Some(0.);
        assert_eq!(
            sample(&support).assess(Instant::now(), Duration::from_secs(1), 2.5),
            LocalRouteAssessment::Clear
        );
        let discontinuity = [
            Some(0.),
            Some(1.),
            Some(2.),
            Some(3.),
            Some(3.),
            Some(3.),
            Some(3.),
        ];
        assert_eq!(
            sample(&discontinuity).assess(Instant::now(), Duration::from_secs(1), 2.5),
            LocalRouteAssessment::UnsafeDrop
        );
    }

    #[test]
    fn polar_fan_is_bounded_forward_and_deterministic() {
        let position = origin();
        let fan = local_vision_points(position, 0.).unwrap();
        assert_eq!(fan.len(), 361);
        assert_eq!(fan.len(), VISION_PROBE_COUNT);
        assert_eq!(fan[0], [20., -10., 5.]);
        assert_eq!(local_vision_points(position, 0.).unwrap(), fan);
        for row in 0..VISION_ROWS {
            for column in 0..VISION_COLUMNS {
                let p = fan[fan_index(row, column)];
                let (x, y) = (p[0] - position.point.x, p[1] - position.point.y);
                assert!((x.hypot(y) - (row as f32 + 0.5) * CELL_DEPTH).abs() < 0.001);
                assert!(x > 0. && y.atan2(x).to_degrees().abs() < 90.);
                assert_eq!(p[2], position.point.z);
            }
        }
        assert_eq!(VISION_RANGE_YARDS, 40.);
        assert_eq!(VISION_FOV_DEGREES, 180.);
        assert_eq!(CELL_DEPTH, 2.);
        assert_eq!(NEAR_VISION_ROWS as f32 * CELL_DEPTH, 10.);
        // Cell centers retain the original near spacing; the outermost
        // functional sample is 39 yards and ±85 degrees within the 40/180 fan.
        let outer = fan[fan_index(VISION_ROWS - 1, 0)];
        let x = outer[0] - position.point.x;
        let y = outer[1] - position.point.y;
        assert!((x.hypot(y) - 39.).abs() < 0.001);
        assert!((y.atan2(x).to_degrees() + 85.).abs() < 0.001);
        let rotated = local_vision_points(position, std::f32::consts::FRAC_PI_2).unwrap();
        assert!(
            rotated[1..].iter().all(|p| p[1] > position.point.y),
            "rotation still samples exclusively the forward half-plane"
        );
        assert!(local_vision_points(position, f32::NAN).is_none());
    }

    #[test]
    fn far_obstacle_and_drop_preview_do_not_replace_local_actionable_evidence() {
        let center = *CENTER_COLUMNS.start();
        let row = VISION_ROWS - 2;
        let mut surfaces = vec![observe(Some(5.), true); VISION_PROBE_COUNT];
        surfaces[fan_index(row, center)] = observe(None, true);
        let far_block = frame(&surfaces);
        assert_eq!(far_block.cells[row][center], VisionCell::Blocked);
        assert_eq!(far_block.cells[row + 1][center], VisionCell::Occluded);
        assert_eq!(far_block.center_clearance_yards, row as f32 * CELL_DEPTH);
        assert!(!far_block.verified_center_blocked());
        assert!(far_block.preferred_opening().is_none());
        surfaces[fan_index(row, center)] = observe(Some(0.), true);
        let far_drop = frame(&surfaces);
        assert_eq!(far_drop.cells[row][center], VisionCell::UnsafeDrop);
        assert!(
            !far_drop.drop_ahead,
            "distant advisory drop cannot change the existing local action gate"
        );
        assert!(!far_drop.verified_center_blocked());
        surfaces[fan_index(0, center)] = observe(Some(0.), true);
        assert!(
            frame(&surfaces).drop_ahead,
            "existing near drop gate remains"
        );
    }

    #[test]
    fn far_preview_only_breaks_ties_between_equally_supported_near_openings() {
        let mut surfaces = vec![observe(Some(5.), true); VISION_PROBE_COUNT];
        let center = VISION_COLUMNS / 2;
        for column in CENTER_COLUMNS.clone() {
            surfaces[fan_index(0, column)] = observe(None, true);
        }
        for column in [center - 3, center - 4] {
            surfaces[fan_index(NEAR_VISION_ROWS + 1, column)] = observe(None, true);
        }
        let preferred = frame(&surfaces).preferred_opening().unwrap();
        assert!(
            preferred.y > origin().point.y,
            "equally supported near openings prefer the longer observed preview"
        );
        assert!((preferred.distance(origin().point) - 5.).abs() < 0.001);

        for column in [center + 2, center + 3] {
            surfaces[fan_index(NEAR_VISION_ROWS - 1, column)] = observe(None, true);
        }
        let preferred = frame(&surfaces).preferred_opening().unwrap();
        assert!(
            preferred.y < origin().point.y,
            "stronger near support wins before distant preview"
        );
        assert!((preferred.distance(origin().point) - 5.).abs() < 0.001);
    }

    #[test]
    fn route_assessment_prefers_supported_near_prefix_without_claiming_clearance() {
        let mut surfaces = vec![observe(Some(5.), true); VISION_PROBE_COUNT];
        for column in CENTER_COLUMNS.clone() {
            surfaces[fan_index(1, column)] = observe(None, true);
        }
        let f = frame(&surfaces);
        let current = origin();
        let straight = [Vec3::new(35., -10., 5.)];
        let side = [Vec3::new(30., -4., 5.)];
        let baseline = f
            .assess_route(f.sampled_at, current, 0., &straight)
            .unwrap();
        let alternative = f.assess_route(f.sampled_at, current, 0., &side).unwrap();
        assert_eq!(baseline.blocked, 1);
        assert_eq!(baseline.unknown, 3);
        assert!(baseline.has_adverse_support());
        assert_eq!(alternative.supported, NEAR_VISION_ROWS);
        assert!(!alternative.has_adverse_support());
        assert!(alternative.preference_over(baseline));
        assert!(!baseline.preference_over(alternative));
        assert!(!alternative.preference_over(alternative));
        assert!(
            f.assess_route(
                f.sampled_at + VISION_MAX_AGE + Duration::from_millis(1),
                current,
                0.,
                &side
            )
            .is_none()
        );

        let stacked = [Vec3::new(35., -10., 12.)];
        let other_floor = f.assess_route(f.sampled_at, current, 0., &stacked).unwrap();
        assert_eq!(other_floor.blocked, 0);
        assert!(other_floor.unknown > 0);
        assert!(!other_floor.has_adverse_support());
        let short = [Vec3::new(21., -10., 5.)];
        let short = f.assess_route(f.sampled_at, current, 0., &short).unwrap();
        assert!(!alternative.preference_over(short));
    }

    #[test]
    fn ranked_openings_are_bounded_and_prefer_verified_near_support() {
        let mut surfaces = vec![observe(Some(5.), true); VISION_PROBE_COUNT];
        for column in CENTER_COLUMNS.clone() {
            surfaces[fan_index(0, column)] = observe(None, true);
        }
        let f = frame(&surfaces);
        let candidates = f.ranked_openings();
        assert_eq!(candidates.len(), 4);
        assert_eq!(candidates.first().copied(), f.preferred_opening());
        assert_eq!(candidates, f.ranked_openings());
        // Ordinary route admission can inspect an alternate opening when a
        // candidate curves away from the otherwise clear center. Recovery
        // still requires the original verified center blockage.
        for column in CENTER_COLUMNS.clone() {
            surfaces[fan_index(0, column)] = observe(Some(5.), true);
        }
        let open = frame(&surfaces);
        assert_eq!(open.ranked_openings().len(), 4);
        assert!(open.preferred_opening().is_none());
    }

    #[test]
    fn expanded_fan_fixed_probe_budget_synthetic_cost() {
        // Report bounded geometry generation and synthetic classification cost;
        // this deliberately excludes actual disk/tile candidate lookup.
        let surfaces = vec![observe(Some(5.), true); VISION_PROBE_COUNT];
        let start = Instant::now();
        const ITERATIONS: u32 = 200;
        for _ in 0..ITERATIONS {
            std::hint::black_box(local_vision_points(origin(), 0.).unwrap());
            std::hint::black_box(frame(&surfaces));
        }
        println!(
            "synthetic {} probes/frame, {} frames, {:.3} ms/frame",
            VISION_PROBE_COUNT,
            ITERATIONS,
            start.elapsed().as_secs_f64() * 1000. / f64::from(ITERATIONS)
        );
        assert_eq!(VISION_PROBE_COUNT, 361);
    }

    #[test]
    fn advisory_fan_distinguishes_missing_tiles_obstacles_and_floor_discontinuity() {
        let mut surfaces = vec![observe(Some(5.), true); VISION_PROBE_COUNT];
        let open = frame(&surfaces);
        assert!(!open.verified_center_blocked());
        assert_eq!(open.center_clearance_yards, VISION_RANGE_YARDS);
        assert!(open.preferred_opening().is_none());

        let center = *CENTER_COLUMNS.start();
        surfaces[fan_index(0, center)] = observe(None, false);
        let uncertain = frame(&surfaces);
        assert_eq!(uncertain.cells[0][center], VisionCell::Unknown);
        assert_eq!(uncertain.cells[1][center], VisionCell::Occluded);
        assert_eq!(uncertain.center_clearance_yards, 0.);
        assert!(!uncertain.verified_center_blocked());
        assert!(uncertain.preferred_opening().is_none());

        surfaces[fan_index(0, center)] = observe(None, true);
        let blocked = frame(&surfaces);
        assert_eq!(blocked.cells[0][center], VisionCell::Blocked);
        assert!(blocked.verified_center_blocked());

        // A fence three yards ahead can stop the next movement segment even
        // though the closest one-yard sample is still on clear ground.
        surfaces[fan_index(0, center)] = observe(Some(5.), true);
        surfaces[fan_index(1, center)] = observe(None, true);
        assert!(frame(&surfaces).verified_center_blocked());
        surfaces[fan_index(0, center)] = observe(None, false);
        assert!(!frame(&surfaces).verified_center_blocked());
        surfaces[fan_index(1, center)] = observe(Some(5.), true);
        surfaces[fan_index(0, center)] = observe(Some(0.), true);
        let drop = frame(&surfaces);
        assert_eq!(drop.cells[0][center], VisionCell::UnsafeDrop);
        assert!(!drop.verified_center_blocked());
        assert!(drop.preferred_opening().is_none());
        assert!(drop.drop_ahead);

        surfaces[fan_index(0, center)] = observe(Some(10.), true);
        let rise = frame(&surfaces);
        assert_eq!(rise.cells[0][center], VisionCell::UnsafeDrop);
        assert!(!rise.verified_center_blocked());
        assert!(rise.preferred_opening().is_none());
        assert!(!rise.drop_ahead);

        // Adjacent floor steps on a steady slope may add up to >2.5 yards.
        for row in 0..VISION_ROWS {
            surfaces[fan_index(row, center)] = observe(Some(5. - row as f32), true);
        }
        let slope = frame(&surfaces);
        assert_eq!(slope.center_clearance_yards, VISION_RANGE_YARDS);
        assert!(!slope.drop_ahead);
    }

    #[test]
    fn unsupported_origin_and_ambiguous_stacked_surface_are_unknown() {
        let mut surfaces = vec![observe(Some(5.), true); VISION_PROBE_COUNT];
        surfaces[0] = observe(Some(2.), true);
        let airborne = frame(&surfaces);
        assert!(
            airborne
                .cells
                .iter()
                .flatten()
                .all(|cell| *cell == VisionCell::Unknown)
        );
        assert!(!airborne.verified_center_blocked());

        surfaces[0] = observe(Some(5.), true);
        let center = fan_index(0, *CENTER_COLUMNS.start());
        // Two different plausible floors around the reference height.
        let mut ambiguous = observe(Some(3.), true);
        let mut alternative = observe(Some(7.), true).candidates.remove(0);
        alternative.identity.polygon = 2;
        ambiguous.candidates.push(alternative);
        ambiguous.candidate_count = 2;
        surfaces[center] = ambiguous;
        let stacked = frame(&surfaces);
        assert_eq!(
            stacked.cells[0][*CENTER_COLUMNS.start()],
            VisionCell::Unknown
        );
        assert!(!stacked.verified_center_blocked());
    }

    #[test]
    fn side_opening_requires_adjacent_contiguous_clear_same_floor_rays() {
        let mut surfaces = vec![observe(None, false); VISION_PROBE_COUNT];
        surfaces[0] = observe(Some(5.), true);
        surfaces[fan_index(0, *CENTER_COLUMNS.start())] = observe(None, true);
        for row in 0..OPENING_ROWS {
            surfaces[fan_index(row, VISION_COLUMNS / 2 + 2)] = observe(Some(5.), true);
        }
        assert!(frame(&surfaces).preferred_opening().is_none());

        for row in 0..OPENING_ROWS {
            surfaces[fan_index(row, VISION_COLUMNS / 2 + 3)] = observe(Some(5.), true);
        }
        let point = frame(&surfaces).preferred_opening().unwrap();
        assert!(point.y > origin().point.y);
        assert!((point.distance(origin().point) - 5.).abs() < 0.001);
        assert_eq!(point.z, origin().point.z);

        surfaces[fan_index(1, VISION_COLUMNS / 2 + 3)] = observe(None, false);
        assert!(frame(&surfaces).preferred_opening().is_none());

        surfaces[fan_index(1, VISION_COLUMNS / 2 + 3)] = observe(Some(7.), true);
        assert!(frame(&surfaces).preferred_opening().is_none());
    }

    #[test]
    fn fan_freshness_checks_age_map_position_and_wrapped_facing() {
        let surfaces = vec![observe(Some(5.), true); VISION_PROBE_COUNT];
        let at = Instant::now();
        let f = LocalVisionFrame::from_observations(
            origin(),
            std::f32::consts::TAU - 0.1,
            at,
            &surfaces,
            2.5,
            None,
        )
        .unwrap();
        assert!(f.is_fresh(at + Duration::from_millis(800), origin(), 0.1));
        assert!(!f.is_fresh(at + Duration::from_millis(1100), origin(), 0.1));
        assert!(!f.is_fresh(at, origin(), 1.));
        assert!(!f.is_fresh(at, WorldPosition { map: 2, ..origin() }, 0.1));
        let moved = WorldPosition {
            point: Vec3::new(23.1, -10., 5.),
            ..origin()
        };
        assert!(!f.is_fresh(at, moved, 0.1));
        assert!(!f.is_fresh(at, origin(), f32::NAN));
    }

    #[test]
    fn evidence_age_includes_the_time_spent_sampling() {
        let now = Instant::now();
        let started_at = now - Duration::from_millis(260);
        let evidence = LocalGeometrySample::new(started_at, sample(&[Some(6.0)]).points);
        assert_eq!(
            evidence.assess(now, Duration::from_millis(250), 2.0),
            LocalRouteAssessment::Stale
        );
    }

    #[test]
    fn invalid_drop_limits_cannot_authorize_movement() {
        let value = sample(&[Some(5.0), Some(1.0)]);
        for invalid in [f32::NAN, f32::INFINITY, -1.0] {
            assert_eq!(
                value.assess(Instant::now(), Duration::from_secs(1), invalid),
                LocalRouteAssessment::Unknown
            );
        }
    }

    #[test]
    fn stale_local_geometry_does_not_authorize_movement() {
        let value = sample(&[Some(2.0), Some(2.0)]);
        assert_eq!(
            value.assess(
                Instant::now() + Duration::from_secs(2),
                Duration::from_secs(1),
                2.0
            ),
            LocalRouteAssessment::Stale
        );
    }

    #[test]
    fn missing_geometry_blocks_and_large_drop_is_unsafe() {
        let hole = LocalGeometrySample::new(
            Instant::now(),
            vec![
                LocalSurfaceSample {
                    available: true,
                    height: Some(2.0),
                    tile: None,
                    polygon: None,
                },
                LocalSurfaceSample {
                    available: true,
                    height: None,
                    tile: None,
                    polygon: None,
                },
            ],
        );
        assert_eq!(
            hole.assess(Instant::now(), Duration::from_secs(1), 2.0),
            LocalRouteAssessment::Blocked
        );
        assert_eq!(
            sample(&[Some(5.0), Some(1.0)]).assess(Instant::now(), Duration::from_secs(1), 2.0),
            LocalRouteAssessment::UnsafeDrop
        );
    }
}
