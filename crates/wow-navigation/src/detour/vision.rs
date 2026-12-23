use std::time::{Duration, Instant};

use super::{cache::LocalSurfaceSample, surface::SurfaceObservation};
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
        if self.points.windows(2).any(|pair| {
            pair[0]
                .height
                .zip(pair[1].height)
                .is_some_and(|(a, b)| (a - b).abs() > max_drop_yards)
        }) {
            return LocalRouteAssessment::UnsafeDrop;
        }
        LocalRouteAssessment::Clear
    }
}

/// Advisory polar fan. Like the compact segment sensor, this only observes
/// static navmesh support; it is not a route search or a movement authority.
pub const VISION_COLUMNS: usize = 10;
pub const VISION_ROWS: usize = 5;
pub const VISION_RANGE_YARDS: f32 = 10.0;
pub const VISION_FOV_DEGREES: f32 = 100.0;
pub const VISION_UPDATE_INTERVAL: Duration = Duration::from_millis(200);
pub const VISION_MAX_AGE: Duration = Duration::from_secs(1);
pub const VISION_MAX_ORIGIN_DELTA: f32 = 3.0;
pub const VISION_MAX_FACING_DELTA: f32 = std::f32::consts::PI / 6.0;
const VISION_ORIGIN_GROUND_TOLERANCE: f32 = 1.0;
const SAME_FLOOR_TOLERANCE: f32 = 1.0;
const AMBIGUOUS_SCORE_MARGIN: f32 = 0.75;
const OPENING_ROWS: usize = 3;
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

#[derive(Clone, Debug)]
pub struct LocalVisionFrame {
    pub origin: WorldPosition,
    pub facing: f32,
    pub sampled_at: Instant,
    pub cells: [[VisionCell; VISION_COLUMNS]; VISION_ROWS],
    pub ground_heights: [[Option<f32>; VISION_COLUMNS]; VISION_ROWS],
    pub center_clearance_yards: f32,
    pub left_clearance_yards: f32,
    pub right_clearance_yards: f32,
    pub drop_ahead: bool,
}

impl LocalVisionFrame {
    /// Missing or occluded samples limit indicated clearance, but do not
    /// count as confirmed obstacles. Only near-center evidence is actionable.
    pub fn verified_center_blocked(&self) -> bool {
        CENTER_COLUMNS.clone().any(|column| {
            self.cells[0][column] == VisionCell::Blocked
                || (self.cells[0][column] == VisionCell::Clear
                    && self.cells[1][column] == VisionCell::Blocked)
        })
    }

    /// Offer one modest side waypoint as a planner input when the near
    /// center is blocked. Require adjacent rays with contiguous known clear
    /// same-floor samples; a single narrow gap or a missing height is not an
    /// opening. The caller still needs a fresh frame and full route checks.
    pub fn preferred_opening(&self) -> Option<Vec3> {
        if !self.verified_center_blocked() {
            return None;
        }
        let points = local_vision_points(self.origin, self.facing)?;
        let same_floor_through_opening = |column: usize| {
            (0..OPENING_ROWS).all(|row| {
                self.cells[row][column] == VisionCell::Clear
                    && self.ground_heights[row][column].is_some_and(|height| {
                        height.is_finite()
                            && (height - self.origin.point.z).abs() <= SAME_FLOOR_TOLERANCE
                    })
            })
        };
        // Rank the guaranteed clear width/depth before the angle, with a
        // deterministic tie. A side waypoint is at least 25 degrees off the
        // center and at the third (five-yard) cell center.
        let candidate = [2usize, 7, 1, 8]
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
                Some((column, clear_width, depth))
            })
            .max_by_key(|&(column, width, depth)| {
                // Prefer the less extreme opening when depth and width agree.
                (
                    width,
                    depth,
                    usize::MAX - (column * 2 + 1).abs_diff(VISION_COLUMNS),
                )
            })?;
        let column = candidate.0;
        let row = OPENING_ROWS - 1;
        let point = points[1 + row * VISION_COLUMNS + column];
        Some(Vec3::new(
            point[0],
            point[1],
            self.ground_heights[row][column]?,
        ))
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

    /// Input includes an origin grounding observation, then exactly 5x10
    /// fan points. An unverified origin (e.g. airborne, missing tile or
    /// moving transport) invalidates the entire local floor interpretation.
    pub(crate) fn from_observations(
        origin: WorldPosition,
        facing: f32,
        sampled_at: Instant,
        surfaces: &[SurfaceObservation],
        max_floor_delta: f32,
    ) -> Option<Self> {
        if !origin.point.is_finite()
            || !facing.is_finite()
            || !max_floor_delta.is_finite()
            || max_floor_delta < 0.0
            || surfaces.len() != 1 + VISION_ROWS * VISION_COLUMNS
        {
            return None;
        }
        let mut cells = [[VisionCell::Unknown; VISION_COLUMNS]; VISION_ROWS];
        let mut drop_ahead = false;
        let mut ground_heights = [[None; VISION_COLUMNS]; VISION_ROWS];
        let origin_height = observed_ground_height(&surfaces[0])
            .filter(|height| (height - origin.point.z).abs() <= VISION_ORIGIN_GROUND_TOLERANCE);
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
                            if CENTER_COLUMNS.contains(&column) && delta < -max_floor_delta {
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
        let clearance = |column: usize| {
            cells
                .iter()
                .position(|row| row[column] != VisionCell::Clear)
                .map_or(VISION_RANGE_YARDS, |row| row as f32 * CELL_DEPTH)
        };
        Some(Self {
            origin,
            facing,
            sampled_at,
            center_clearance_yards: CENTER_COLUMNS
                .clone()
                .map(clearance)
                .fold(VISION_RANGE_YARDS, f32::min),
            left_clearance_yards: (0..*CENTER_COLUMNS.start())
                .map(clearance)
                .fold(0., f32::max),
            right_clearance_yards: (*CENTER_COLUMNS.end() + 1..VISION_COLUMNS)
                .map(clearance)
                .fold(0., f32::max),
            cells,
            ground_heights,
            drop_ahead,
        })
    }
}

fn observed_ground_height(surface: &SurfaceObservation) -> Option<f32> {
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
/// are within ten yards; no random directions or unbounded terrain scans.
pub(crate) fn local_vision_points(
    origin: WorldPosition,
    facing: f32,
) -> Option<[[f32; 3]; 1 + VISION_ROWS * VISION_COLUMNS]> {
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

pub(super) const MAX_LOCAL_VISION_POINTS: usize = 32;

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
        LocalVisionFrame::from_observations(origin(), 0., Instant::now(), surfaces, 2.5).unwrap()
    }

    fn fan_index(row: usize, column: usize) -> usize {
        1 + row * VISION_COLUMNS + column
    }

    #[test]
    fn polar_fan_is_bounded_forward_and_deterministic() {
        let position = origin();
        let fan = local_vision_points(position, 0.).unwrap();
        assert_eq!(fan.len(), 51);
        assert_eq!(fan[0], [20., -10., 5.]);
        assert_eq!(local_vision_points(position, 0.).unwrap(), fan);
        for row in 0..VISION_ROWS {
            for column in 0..VISION_COLUMNS {
                let p = fan[fan_index(row, column)];
                let (x, y) = (p[0] - position.point.x, p[1] - position.point.y);
                assert!((x.hypot(y) - (row as f32 + 0.5) * CELL_DEPTH).abs() < 0.001);
                assert!(x > 0. && y.atan2(x).to_degrees().abs() < 50.);
                assert_eq!(p[2], position.point.z);
            }
        }
        assert!(local_vision_points(position, f32::NAN).is_none());
    }

    #[test]
    fn advisory_fan_distinguishes_missing_tiles_obstacles_and_floor_discontinuity() {
        let mut surfaces = vec![observe(Some(5.), true); 51];
        let open = frame(&surfaces);
        assert!(!open.verified_center_blocked());
        assert_eq!(open.center_clearance_yards, 10.);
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
        assert_eq!(slope.center_clearance_yards, 10.);
        assert!(!slope.drop_ahead);
    }

    #[test]
    fn unsupported_origin_and_ambiguous_stacked_surface_are_unknown() {
        let mut surfaces = vec![observe(Some(5.), true); 51];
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
        let mut surfaces = vec![observe(None, false); 51];
        surfaces[0] = observe(Some(5.), true);
        surfaces[fan_index(0, *CENTER_COLUMNS.start())] = observe(None, true);
        for row in 0..OPENING_ROWS {
            surfaces[fan_index(row, 7)] = observe(Some(5.), true);
        }
        assert!(frame(&surfaces).preferred_opening().is_none());

        for row in 0..OPENING_ROWS {
            surfaces[fan_index(row, 8)] = observe(Some(5.), true);
        }
        let point = frame(&surfaces).preferred_opening().unwrap();
        assert!(point.y > origin().point.y);
        assert!((point.distance(origin().point) - 5.).abs() < 0.001);
        assert_eq!(point.z, origin().point.z);

        surfaces[fan_index(1, 8)] = observe(None, false);
        assert!(frame(&surfaces).preferred_opening().is_none());

        surfaces[fan_index(1, 8)] = observe(Some(7.), true);
        assert!(frame(&surfaces).preferred_opening().is_none());
    }

    #[test]
    fn fan_freshness_checks_age_map_position_and_wrapped_facing() {
        let surfaces = vec![observe(Some(5.), true); 51];
        let at = Instant::now();
        let f = LocalVisionFrame::from_observations(
            origin(),
            std::f32::consts::TAU - 0.1,
            at,
            &surfaces,
            2.5,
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
