use std::time::{Duration, Instant};

use super::{cache::LocalSurfaceSample, surface::SurfaceObservation};
use crate::vmap::StaticClearance;
use wow_domain::{Vec3, WorldPosition};

/// A bounded snapshot of navmesh evidence along a short local movement segment.
/// Missing geometry is unknown and therefore cannot authorize movement.
#[derive(Clone, Debug)]
pub struct LocalGeometrySample {
    sampled_at: Instant,
    // Captured from the same actual static tile read, not a later sample.
    pub(super) asset_evidence: Option<Vec<(std::path::PathBuf, crate::terrain::AssetIdentity)>>,
    pub points: Vec<LocalSurfaceSample>,
    // Identity of the very same selected support sample, not another floor query.
    pub(crate) unsupported_corner: Option<Vec3>,
    pub(crate) exact_surfaces: Vec<Option<super::surface::RouteSurface>>,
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
        Self {
            sampled_at,
            asset_evidence: None,
            points,
            unsupported_corner: None,
            exact_surfaces: Vec::new(),
        }
    }

    /// True only for a single interior rasterization seam between two distinct,
    /// available polygons at the same floor height (<= 0.25 yd delta).
    /// Endpoint gaps, consecutive gaps, same-polygon holes, unkeyed synthetic
    /// probes, and large height deltas return `false`.
    pub(crate) fn is_bridged_polygon_seam(&self, index: usize) -> bool {
        if index == 0 || index + 1 >= self.points.len() {
            return false;
        }
        let prev = &self.points[index - 1];
        let next = &self.points[index + 1];
        let (Some(h1), Some(h2)) = (prev.height, next.height) else {
            return false;
        };
        let (Some(t1), Some(p1), Some(t2), Some(p2)) =
            (prev.tile, prev.polygon, next.tile, next.polygon)
        else {
            return false;
        };
        h1.is_finite() && h2.is_finite() && (t1, p1) != (t2, p2) && (h1 - h2).abs() <= 0.25
    }

    pub(crate) fn assets_current(&self) -> bool {
        self.asset_evidence.as_ref().map_or(cfg!(test), |assets| {
            (!assets.is_empty() || self.points.iter().all(|point| !point.available))
                && assets
                    .iter()
                    .all(|(path, identity)| crate::terrain::asset_identity(path) == Some(*identity))
        })
    }

    /// Only complete samples of unchanged assets with bounded floor changes authorize a step.
    pub fn assess(&self, now: Instant, max_drop_yards: f32) -> LocalRouteAssessment {
        if now < self.sampled_at || !self.assets_current() {
            return LocalRouteAssessment::Stale;
        }
        if !max_drop_yards.is_finite()
            || max_drop_yards < 0.0
            || self.points.is_empty()
            || self.points.iter().any(|point| !point.available)
        {
            return LocalRouteAssessment::Unknown;
        }
        if self.unsupported_corner.is_some() {
            return LocalRouteAssessment::UnsafeDrop;
        }
        // Only a single interior rasterization seam between two distinct,
        // available polygons at the same floor height (<= 0.25 yd delta) is
        // treated as bridged. The independent VMAP swept-body check still
        // rejects any physical obstacle across the step.
        if self
            .points
            .iter()
            .enumerate()
            .any(|(index, point)| point.height.is_none() && !self.is_bridged_polygon_seam(index))
        {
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
// One observation batch: dense exact-axis near rays, independent coarse far rays.
pub const VISION_COLUMNS: usize = 19;
pub const VISION_NEAR_RADII: [f32; 11] = [0.25, 0.5, 1., 1.5, 2., 3., 4., 6., 8., 10., 12.];
pub const VISION_FAR_RADII: [f32; 8] = [15., 18., 21., 24., 28., 32., 36., 40.];
pub const VISION_NEAR_ROWS: usize = VISION_NEAR_RADII.len();
pub const VISION_FAR_COLUMNS: usize = 18;
pub const VISION_ROWS: usize = VISION_NEAR_ROWS + VISION_FAR_RADII.len();
pub const VISION_RANGE_YARDS: f32 = 40.0;
pub const VISION_NEAR_RANGE_YARDS: f32 = 12.0;
pub const VISION_FOV_DEGREES: f32 = 180.0;
pub const VISION_PROBE_COUNT: usize =
    1 + VISION_NEAR_ROWS * VISION_COLUMNS + VISION_FAR_RADII.len() * VISION_FAR_COLUMNS;
pub(crate) const VISION_COLLISION_PROBE_LIMIT: usize = 90;
const NEAR_VISION_ROWS: usize = VISION_NEAR_ROWS;

// Storage is rectangular to keep one frame; the final column of each far
// row is unused, never sampled, and must remain Unknown.
pub(crate) const fn vision_row_columns(row: usize) -> usize {
    if row < NEAR_VISION_ROWS {
        VISION_COLUMNS
    } else {
        VISION_FAR_COLUMNS
    }
}

pub(crate) const fn vision_probe_index(row: usize, column: usize) -> usize {
    assert!(row < VISION_ROWS && column < vision_row_columns(row));
    if row < NEAR_VISION_ROWS {
        1 + row * VISION_COLUMNS + column
    } else {
        1 + NEAR_VISION_ROWS * VISION_COLUMNS
            + (row - NEAR_VISION_ROWS) * VISION_FAR_COLUMNS
            + column
    }
}

fn radius(row: usize) -> f32 {
    if row < NEAR_VISION_ROWS {
        VISION_NEAR_RADII[row]
    } else {
        VISION_FAR_RADII[row - NEAR_VISION_ROWS]
    }
}

fn angle_offset(row: usize, column: usize) -> f32 {
    let degrees = if row < NEAR_VISION_ROWS {
        column as f32 * 10. - 90.
    } else {
        column as f32 * 10. - 85.
    };
    degrees.to_radians()
}

pub const VISION_UPDATE_INTERVAL: Duration = Duration::from_millis(200);
pub const VISION_MAX_FACING_DELTA: f32 = std::f32::consts::PI / 6.0;
pub(crate) const VISION_ORIGIN_GROUND_TOLERANCE: f32 = 1.0;
const SAME_FLOOR_TOLERANCE: f32 = 1.0;
const AMBIGUOUS_SCORE_MARGIN: f32 = 0.75;
const OPENING_ROWS: usize = 3;
const ROUTE_ASSESSMENT_WAYPOINTS: usize = 128;
const ROUTE_SAMPLE_RADII: [f32; 10] = [0.25, 0.5, 1., 1.5, 2., 3., 4., 6., 8., 10.];
const CENTER_CHECK_ROWS: usize = 6;
const CENTER_COLUMNS: std::ops::RangeInclusive<usize> =
    VISION_COLUMNS / 2 - 1..=VISION_COLUMNS / 2 + 1;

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
    /// Physical contact at the observed feet; never use the mesh offset as grade.
    pub physical_anchor_z: Option<f32>,
    /// Distinguishes missing/ambiguous surface, offset, and independent support.
    pub origin_support: VisionOriginSupport,
    pub origin: WorldPosition,
    pub facing: f32,
    pub sampled_at: Instant,
    /// Exact static source identities of this advisory survey. Missing or
    /// changed sources cannot be treated as valid local evidence.
    pub assets: Option<crate::VisionAssetEvidence>,
    pub cells: [[VisionCell; VISION_COLUMNS]; VISION_ROWS],
    /// Completed surveys have measured near contact heights and independent far mesh heights.
    pub ground_heights: [[Option<f32>; VISION_COLUMNS]; VISION_ROWS],
    /// Original mesh support, including cells outside the bounded static sweep.
    /// This is only advisory; it cannot establish grade, clearance or a remembered obstruction.
    pub mesh_heights: [[Option<f32>; VISION_COLUMNS]; VISION_ROWS],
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

/// Advisory near-field corridor bounded by adjacent continuous observed rays.
/// The sampled chain is not an executable path: only the exact ground planner
/// may prove the seams, intervening geometry, grade and body clearance.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct VisionCorridorHint {
    pub left_angle: f32,
    pub right_angle: f32,
    pub depth_yards: f32,
    pub min_height: f32,
    pub max_height: f32,
    /// Observed consecutive near-ray elevation change; not a proven floor crossing.
    pub signed_elevation_trend_yards: Option<f32>,
    pub samples: Vec<Vec3>,
}

impl VisionCorridorHint {
    /// Signed elevation from consecutive supported, independently clear
    /// near samples. A single different-floor point is not a trend.
    fn elevation_trend(&self, anchor_z: f32) -> Option<f32> {
        let end = self.samples.last()?.z;
        let delta = end - anchor_z;
        if !delta.is_finite() || delta.abs() <= SAME_FLOOR_TOLERANCE {
            return None;
        }
        let sign = delta.signum();
        let mut previous = anchor_z;
        let mut changes = 0;
        for sample in &self.samples {
            let advance = (sample.z - previous) * sign;
            if advance < -0.01 || !advance.is_finite() {
                return None;
            }
            changes += usize::from(advance > 0.01);
            previous = sample.z;
        }
        (changes >= 2).then_some(delta)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VisionDirectionalReason {
    ClearToNearFieldLimit,
    StaticObstruction,
    UnsupportedGround,
    UnsafeElevation,
    Unknown,
    Occluded,
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct VisionDirectionalEvidence {
    pub heading: f32,
    pub checked_depth_yards: f32,
    pub reason: VisionDirectionalReason,
}

impl LocalVisionFrame {
    /// Missing or occluded samples limit indicated clearance, but do not
    /// count as confirmed obstacles. Only near-center evidence is actionable.
    pub fn verified_center_blocked(&self) -> bool {
        self.verified_heading_blocked(self.facing)
    }

    /// Evaluate the current heading against the observed world-space rays,
    /// not the center of a cached frame. The wider frame-reuse tolerance
    /// does not relocate an obstruction or manufacture unseen evidence.
    pub fn verified_heading_blocked(&self, heading: f32) -> bool {
        let delta = |angle: f32| {
            (angle - heading + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU)
                - std::f32::consts::PI
        };
        if !heading.is_finite() || delta(self.facing).abs() > VISION_MAX_FACING_DELTA + 1e-6 {
            return false;
        }
        (0..VISION_COLUMNS).any(|column| {
            delta(self.facing + angle_offset(0, column)).abs() <= 10_f32.to_radians() + 1e-6
                && (0..CENTER_CHECK_ROWS).any(|row| {
                    self.cells[row][column] == VisionCell::Blocked
                        || self.static_clearance[row][column] == StaticClearance::Blocked
                })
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
        // A center drop limits its own sampled rays. It cannot erase
        // independent adjacent corridors which terminate on known support.
        let Some(points) = local_vision_points(self.origin, self.facing) else {
            return Vec::new();
        };
        // Compare a physical endpoint to the physical anchor, or an unprobed
        // mesh endpoint to the mesh anchor. Preserve the support-only planner
        // hint beyond the finite static sweep without calling it verified.
        let height_and_anchor = |row: usize, column: usize| {
            self.ground_heights[row][column]
                .map(|z| (z, self.near_height_anchor()))
                .or_else(|| {
                    (!require_static)
                        .then_some((self.mesh_heights[row][column]?, self.surface_anchor_z?))
                })
        };
        let depth = |column: usize| {
            (0..NEAR_VISION_ROWS)
                .take_while(|&row| {
                    self.cells[row][column] == VisionCell::Clear
                        && (if require_static {
                            self.static_clearance[row][column] == StaticClearance::Clear
                        } else {
                            self.static_clearance[row][column] != StaticClearance::Blocked
                        })
                        && height_and_anchor(row, column).is_some_and(|(height, anchor)| {
                            height.is_finite() && (height - anchor).abs() <= SAME_FLOOR_TOLERANCE
                        })
                })
                .count()
        };
        let center = VISION_COLUMNS / 2;
        let mut candidates: Vec<_> = [center - 3, center + 3, center - 4, center + 4]
            .into_iter()
            .filter_map(|column| {
                let own = depth(column);
                let left = depth(column - 1);
                let right = depth(column + 1);
                let shared = own.min(left.max(right));
                if shared < OPENING_ROWS {
                    return None;
                }
                let width = 1 + usize::from(left >= shared) + usize::from(right >= shared);
                // A nearby verified turn may be short; ordinary opening
                // waypoints remain modest (at most six yards).
                let row = (shared - 1).min(7);
                // Independent far support only breaks near-field ties.
                let preview = [column - 1, column]
                    .into_iter()
                    .map(|ray| {
                        let anchor = self.mesh_heights[shared - 1][column]?;
                        let mut count = 0;
                        for row in NEAR_VISION_ROWS..VISION_ROWS {
                            match self.cells[row][ray] {
                                VisionCell::Clear => {
                                    let height = self.ground_heights[row][ray]?;
                                    if !height.is_finite()
                                        || (height - anchor).abs() > SAME_FLOOR_TOLERANCE
                                    {
                                        return None;
                                    }
                                    count += 1;
                                }
                                VisionCell::Blocked => break,
                                _ => return None,
                            }
                        }
                        Some(count)
                    })
                    .try_fold(0, |best, score| Some(best.max(score?)));
                Some((column, width, shared, preview, row))
            })
            .collect();
        // Do not compare known preview with an unproved other-floor
        // preview. Fall back to the same deterministic near-field tie rule
        // for every candidate in the affected equal-near-support group.
        let incomparable: Vec<_> = candidates
            .iter()
            .filter_map(|&(_, width, shared, preview, _)| {
                preview.is_none().then_some((width, shared))
            })
            .collect();
        candidates.sort_by_key(|&(column, width, near_depth, preview_depth, _)| {
            std::cmp::Reverse((
                width,
                near_depth,
                if incomparable.contains(&(width, near_depth)) {
                    0
                } else {
                    preview_depth.unwrap_or(0)
                },
                usize::MAX - column.abs_diff(center),
                column,
            ))
        });
        candidates
            .into_iter()
            .filter_map(|(column, _, _, _, row)| {
                let point = points[vision_probe_index(row, column)];
                Some(Vec3::new(
                    point[0],
                    point[1],
                    height_and_anchor(row, column)?.0,
                ))
            })
            .collect()
    }

    /// Report the first limiting evidence along each near-field direction.
    /// Unknown static body clearance remains unknown; sampled mesh support
    /// cannot identify a wall, furniture item, or observed NPC by itself.
    pub fn directional_evidence(&self) -> Vec<VisionDirectionalEvidence> {
        (0..VISION_COLUMNS)
            .map(|column| {
                let heading = self.facing + angle_offset(0, column);
                let mut depth = 0.;
                let mut reason = VisionDirectionalReason::ClearToNearFieldLimit;
                for row in 0..NEAR_VISION_ROWS {
                    reason = match (self.cells[row][column], self.static_clearance[row][column]) {
                        (_, StaticClearance::Blocked) => VisionDirectionalReason::StaticObstruction,
                        (VisionCell::Blocked, _) => VisionDirectionalReason::UnsupportedGround,
                        (VisionCell::UnsafeDrop, _) => VisionDirectionalReason::UnsafeElevation,
                        (VisionCell::Occluded, _) => VisionDirectionalReason::Occluded,
                        (VisionCell::Clear, StaticClearance::Clear) => {
                            depth = radius(row);
                            continue;
                        }
                        _ => VisionDirectionalReason::Unknown,
                    };
                    break;
                }
                VisionDirectionalEvidence {
                    heading,
                    checked_depth_yards: depth,
                    reason,
                }
            })
            .collect()
    }

    /// Offer a bounded set of near-field continuous support gradients for the
    /// existing route planner, including ascending or descending rays. Every
    /// contributing cell has independent static Clear evidence; the sampler
    /// already tested local grade on each radial leg. Adjacent rays establish
    /// a surveyed angular bound, not a proven lateral crossing.
    pub fn ranked_connected_corridors(&self) -> Vec<VisionCorridorHint> {
        let corridors = self.connected_corridors();
        // Retain a surveyed ascent and descent where present within the
        // existing diagnostic hint cap. Neither is an execution proof.
        let mut ranked = Vec::new();
        for sign in [1., -1.] {
            if let Some(hint) = corridors.iter().find(|hint| {
                hint.signed_elevation_trend_yards
                    .is_some_and(|delta| delta.signum() == sign)
            }) {
                ranked.push(hint.clone());
            }
        }
        for hint in corridors {
            if !ranked.contains(&hint) {
                ranked.push(hint);
            }
            if ranked.len() == 4 {
                break;
            }
        }
        ranked
    }

    fn confirmed_ray_depth(&self, column: usize) -> usize {
        (0..NEAR_VISION_ROWS)
            .take_while(|&row| {
                self.cells[row][column] == VisionCell::Clear
                    && self.static_clearance[row][column] == StaticClearance::Clear
                    && self.ground_heights[row][column].is_some_and(f32::is_finite)
            })
            .count()
    }

    /// The existing adjacent-ray support depth for a world-space opening.
    /// Independent static clearance and known ground are required; a new
    /// timestamp or rotation alone is not stronger directional evidence.
    pub fn verified_opening_direction_depth(&self, point: Vec3) -> usize {
        let Some(column) = self.opening_column(point) else {
            return 0;
        };
        let adjacent = column
            .checked_sub(1)
            .map_or(0, |c| self.confirmed_ray_depth(c))
            .max(if column + 1 < VISION_COLUMNS {
                self.confirmed_ray_depth(column + 1)
            } else {
                0
            });
        self.confirmed_ray_depth(column).min(adjacent)
    }

    fn opening_column(&self, point: Vec3) -> Option<usize> {
        let delta = Vec3::new(
            point.x - self.origin.point.x,
            point.y - self.origin.point.y,
            0.,
        );
        if !delta.is_finite() || delta.x.hypot(delta.y) == 0. {
            return None;
        }
        let heading = delta.y.atan2(delta.x);
        let difference = |column: usize| {
            let angle = self.facing + angle_offset(0, column) - heading;
            angle.sin().atan2(angle.cos()).abs()
        };
        let column =
            (0..VISION_COLUMNS).min_by(|&a, &b| difference(a).total_cmp(&difference(b)))?;
        (difference(column) <= 5_f32.to_radians() + f32::EPSILON).then_some(column)
    }

    /// A support-only continuation is a planner input, never a verified
    /// opening or execution proof. Reuse an existing same-floor adjacent
    /// mesh corridor, a verified static-clear prefix and a known blocked
    /// center. Unknown body coverage cannot veto the exact planner; any
    /// observed adverse cell along the candidate does.
    fn supported_continuation_hint(&self, corridors: &[VisionCorridorHint]) -> Option<Vec3> {
        if !self.verified_center_blocked() {
            return None;
        }
        let depth = corridors.first()?.depth_yards;
        let directions = self.directional_evidence();
        let distance =
            |point: Vec3| (point.x - self.origin.point.x).hypot(point.y - self.origin.point.y);
        self.ranked_openings()
            .into_iter()
            .filter(|&point| {
                distance(point) > depth
                    && self.verified_opening_direction_depth(point) >= OPENING_ROWS
                    && self.opening_column(point).is_some_and(|column| {
                        directions[column].reason == VisionDirectionalReason::Unknown
                    })
            })
            .reduce(|first, candidate| {
                if distance(candidate) > distance(first) {
                    candidate
                } else {
                    first
                }
            })
    }

    /// Rank an already sampled corner only when two adjacent clear rays
    /// extend past a neighboring observed body obstruction. An adverse
    /// exit on either supporting ray is not a corner continuation. This is
    /// only a planner hint; exact route and body clearance checks still own it.
    fn verified_corner_opening(&self, corridors: &[VisionCorridorHint]) -> Option<Vec3> {
        if !self.verified_center_blocked() {
            return None;
        }
        let anchor = self.near_height_anchor();
        let directions = self.directional_evidence();
        let blocked_exit = |column: usize| {
            matches!(
                directions[column].reason,
                VisionDirectionalReason::StaticObstruction
                    | VisionDirectionalReason::UnsupportedGround
                    | VisionDirectionalReason::UnsafeElevation
            )
        };
        let index = |angle: f32| {
            (0..VISION_COLUMNS)
                .min_by(|&a, &b| {
                    (self.facing + angle_offset(0, a) - angle)
                        .abs()
                        .total_cmp(&(self.facing + angle_offset(0, b) - angle).abs())
                })
                .unwrap_or(0)
        };
        corridors.iter().find_map(|hint| {
            if (hint.min_height - anchor).abs() > SAME_FLOOR_TOLERANCE
                || (hint.max_height - anchor).abs() > SAME_FLOOR_TOLERANCE
            {
                return None;
            }
            let depth = hint.samples.len();
            let low = index(hint.left_angle);
            let high = index(hint.right_angle);
            (low..high)
                .any(|column| {
                    if blocked_exit(column) || blocked_exit(column + 1) {
                        return false;
                    }
                    [
                        column.checked_sub(1),
                        (column + 2 < VISION_COLUMNS).then_some(column + 2),
                    ]
                    .into_iter()
                    .flatten()
                    .any(|neighbor| {
                        (0..depth.saturating_sub(1)).any(|row| {
                            self.static_clearance[row][neighbor] == StaticClearance::Blocked
                                && self.ground_heights[row][neighbor].is_some_and(|z| {
                                    z.is_finite() && (z - anchor).abs() <= SAME_FLOOR_TOLERANCE
                                })
                        })
                    })
                })
                .then(|| hint.samples.last().copied())
                .flatten()
        })
    }

    pub(crate) fn connected_corridors(&self) -> Vec<VisionCorridorHint> {
        let Some(points) = local_vision_points(self.origin, self.facing) else {
            return Vec::new();
        };
        if !matches!(
            self.origin_support,
            VisionOriginSupport::Navmesh | VisionOriginSupport::VerifiedContact
        ) {
            return Vec::new();
        }
        let depth = |column: usize| self.confirmed_ray_depth(column);
        let mut candidates = Vec::new();
        for column in 1..VISION_COLUMNS - 1 {
            let left = depth(column - 1);
            let right = depth(column + 1);
            let center = depth(column);
            let shared_depth = center.min(left.max(right));
            if shared_depth < OPENING_ROWS {
                continue;
            }
            let low = column - usize::from(left >= shared_depth);
            let high = column + usize::from(right >= shared_depth);
            let mut min_height = self.origin.point.z;
            let mut max_height = self.origin.point.z;
            let mut samples = Vec::with_capacity(shared_depth);
            for row in 0..shared_depth {
                let height = self.ground_heights[row][column].expect("finite surveyed height");
                let point = points[vision_probe_index(row, column)];
                samples.push(Vec3::new(point[0], point[1], height));
                for ray in low..=high {
                    let height = self.ground_heights[row][ray].expect("finite surveyed height");
                    min_height = min_height.min(height);
                    max_height = max_height.max(height);
                }
            }
            let left_angle = self.facing + angle_offset(0, low);
            let right_angle = self.facing + angle_offset(0, high);
            let mut hint = VisionCorridorHint {
                left_angle,
                right_angle,
                depth_yards: radius(shared_depth - 1),
                min_height,
                max_height,
                signed_elevation_trend_yards: None,
                samples,
            };
            hint.signed_elevation_trend_yards = hint.elevation_trend(self.near_height_anchor());
            candidates.push((
                shared_depth,
                high - low,
                column.abs_diff(VISION_COLUMNS / 2),
                hint,
            ));
        }
        candidates.sort_by_key(|(depth, width, center_offset, _)| {
            (
                std::cmp::Reverse(*depth),
                std::cmp::Reverse(*width),
                *center_offset,
            )
        });
        candidates.into_iter().map(|(_, _, _, hint)| hint).collect()
    }

    /// Compare existing near-field observations with a bounded route prefix.
    /// Inspect the original fan cells at bounded nonuniform distances along the path;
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
        self.assess_world_route(current, points, NEAR_VISION_ROWS)
    }

    /// Query an advisory future anchor in the world-space fan without
    /// pretending that the actor already occupies it. Freshness remains
    /// anchored to the actual current pose. Far samples carry support only,
    /// never static clearance, and an incompatible anchor floor is unknown.
    pub fn assess_covered_route(
        &self,
        now: Instant,
        actual: WorldPosition,
        facing: f32,
        anchor: WorldPosition,
        points: &[Vec3],
    ) -> Option<RouteVisionEvidence> {
        if !self.is_fresh(now, actual, facing) || anchor.map != actual.map {
            return None;
        }
        if anchor.point.distance(self.origin.point) > 0.05 {
            let (row, column) = self.fan_cell(anchor.point, VISION_ROWS)?;
            if self.cells[row][column] != VisionCell::Clear
                || !self
                    .advisory_height(row, column)
                    .is_some_and(|height| (height - anchor.point.z).abs() <= SAME_FLOOR_TOLERANCE)
            {
                return None;
            }
        }
        self.assess_world_route(anchor, points, VISION_ROWS)
    }

    /// Bound distinct surveyed opening endpoints before graph ranking.
    pub fn verified_opening_candidates(&self) -> Vec<Vec3> {
        self.verified_opening_candidates_toward(self.origin.point)
    }

    /// Reserve one of the existing four slots for a supported elevation
    /// trend toward the destination. A stair can face away from the goal's
    /// horizontal chord; the exact route planner still proves the path.
    pub fn verified_opening_candidates_toward(&self, destination: Vec3) -> Vec<Vec3> {
        self.opening_candidates_toward(destination, false)
    }

    /// The exact route planner may also inspect one supported continuation
    /// whose body evidence is still unknown, within the same four slots.
    /// No caller may execute this hint directly.
    pub fn planner_opening_candidates_toward(&self, destination: Vec3) -> Vec<Vec3> {
        self.opening_candidates_toward(destination, true)
    }

    fn opening_candidates_toward(
        &self,
        destination: Vec3,
        allow_supported_advisory: bool,
    ) -> Vec<Vec3> {
        let corridors = self.connected_corridors();
        let goal_delta = destination.z - self.origin.point.z;
        let elevation = (goal_delta.abs() > SAME_FLOOR_TOLERANCE)
            .then(|| {
                corridors.iter().find(|hint| {
                    hint.signed_elevation_trend_yards
                        .is_some_and(|delta| delta.signum() == goal_delta.signum())
                })
            })
            .flatten()
            .and_then(|hint| hint.samples.last().copied());
        let corner = self.verified_corner_opening(&corridors);
        let supported = allow_supported_advisory
            .then(|| self.supported_continuation_hint(&corridors))
            .flatten();
        // Preserve one genuinely deep checked corridor before shallow fixed
        // rays can consume every slot. For a known blocker, the support-only
        // continuation is inspected once by the exact planner first.
        let deepest = (allow_supported_advisory && self.verified_center_blocked())
            .then(|| corridors.first()?.samples.last().copied())
            .flatten();
        let mut candidates = Vec::new();
        for point in elevation
            .into_iter()
            .chain(corner)
            .chain(supported)
            .chain(deepest)
            .chain(self.ranked_verified_openings())
            .chain(
                corridors
                    .into_iter()
                    .filter_map(|hint| hint.samples.last().copied()),
            )
        {
            if candidates
                .iter()
                .all(|prior: &Vec3| prior.distance(point) > 0.15)
            {
                candidates.push(point);
                if candidates.len() == 4 {
                    break;
                }
            }
        }
        candidates
    }

    /// A loaded but unsupported far cell beside this raw corridor can justify
    /// inspecting its continuation. This is deliberately only a search trigger:
    /// sparse far samples do not observe continuous ground or body clearance.
    pub fn far_support_gap_near_route(&self, points: &[Vec3]) -> bool {
        points.iter().take(ROUTE_ASSESSMENT_WAYPOINTS).any(|point| {
            let Some((row, column)) = self.fan_cell(*point, VISION_ROWS) else {
                return false;
            };
            if row < NEAR_VISION_ROWS {
                return false;
            }
            let mut adjacent = column.saturating_sub(1)..=(column + 1).min(VISION_FAR_COLUMNS - 1);
            adjacent
                .clone()
                .any(|c| self.cells[row][c] == VisionCell::Blocked)
                && adjacent.any(|c| {
                    self.cells[row][c] == VisionCell::Clear
                        && self.ground_heights[row][c].is_some_and(|z| {
                            z.is_finite() && (z - point.z).abs() <= SAME_FLOOR_TOLERANCE
                        })
                })
        })
    }

    /// Offer deeper support-only points when an exact checked continuation
    /// has already failed. These are ordinary via candidates, not openings
    /// verified for movement or evidence against another direction. Use the
    /// same sampled fan, with paired near rays and independent far samples.
    /// A near/far gap always needs the normal route planner and swept-body
    /// proof. No new scan, ray, actor turn, or wider candidate limit.
    pub fn far_continuation_candidates(&self, rejected_endpoint: Vec3) -> Vec<Vec3> {
        if !matches!(
            self.origin_support,
            VisionOriginSupport::Navmesh | VisionOriginSupport::VerifiedContact
        ) {
            return Vec::new();
        }
        let dx = rejected_endpoint.x - self.origin.point.x;
        let dy = rejected_endpoint.y - self.origin.point.y;
        let distance = dx.hypot(dy);
        if !distance.is_finite() || distance <= VISION_NEAR_RANGE_YARDS {
            return Vec::new();
        }
        let Some(far_row) = VISION_FAR_RADII
            .iter()
            .position(|&radius| radius >= distance)
        else {
            return Vec::new();
        };
        let row = NEAR_VISION_ROWS + far_row;
        let Some(points) = local_vision_points(self.origin, self.facing) else {
            return Vec::new();
        };
        let supported = |column: usize| -> Option<f32> {
            // Each far ray lies between two near rays. Require a checked
            // adjacent-ray prefix and continuous advisory support on both
            // before proposing a distinct distant contact. Neither the
            // far steps nor the near/far gap have body clearance evidence.
            let near = [column, column + 1];
            if near.iter().any(|&c| {
                self.confirmed_ray_depth(c) < OPENING_ROWS
                    || (0..NEAR_VISION_ROWS).any(|r| {
                        self.cells[r][c] != VisionCell::Clear
                            || self.static_clearance[r][c] == StaticClearance::Blocked
                            || !self.mesh_heights[r][c].is_some_and(f32::is_finite)
                    })
            }) {
                return None;
            }
            let mut previous = (self.mesh_heights[NEAR_VISION_ROWS - 1][column]?
                + self.mesh_heights[NEAR_VISION_ROWS - 1][column + 1]?)
                / 2.;
            for r in NEAR_VISION_ROWS..=row {
                let height = self.ground_heights[r][column]?;
                if self.cells[r][column] != VisionCell::Clear
                    || !height.is_finite()
                    || (height - previous).abs() > SAME_FLOOR_TOLERANCE
                {
                    return None;
                }
                previous = height;
            }
            // Use a nearby own-floor observation to avoid an isolated return
            // on a different floor. This does not verify a passage between them.
            let neighbor = [
                column.checked_sub(1),
                (column + 1 < VISION_FAR_COLUMNS).then_some(column + 1),
            ]
            .into_iter()
            .flatten()
            .any(|c| {
                self.cells[row][c] == VisionCell::Clear
                    && self.ground_heights[row][c].is_some_and(|z| {
                        z.is_finite() && (z - previous).abs() <= SAME_FLOOR_TOLERANCE
                    })
            });
            neighbor.then_some(previous)
        };
        // Reserve the two inner bands and two wider bands of the existing
        // symmetric far fan. Try the side away from this specific rejected
        // approach first; the other side remains a legitimate proposal.
        // Bands are samples, never scripted heading instructions.
        let offset = (dy.atan2(dx) - self.facing + std::f32::consts::PI)
            .rem_euclid(std::f32::consts::TAU)
            - std::f32::consts::PI;
        let mid = VISION_FAR_COLUMNS / 2;
        let bands = if offset <= 0. {
            [mid + 1, mid - 2, mid + 3, mid - 4]
        } else {
            [mid - 2, mid + 1, mid - 4, mid + 3]
        };
        // The failed bearing can lie near an edge of the current survey.
        // Fill vacant slots from that measured part of the fan, keeping both
        // the original order and the same per-ray evidence requirements.
        let mut other = (0..VISION_FAR_COLUMNS)
            .filter(|c| !bands.contains(c))
            .collect::<Vec<_>>();
        other.sort_by(|&a, &b| {
            let gap = |col| (angle_offset(row, col) - offset).abs();
            gap(a).total_cmp(&gap(b))
        });
        bands
            .into_iter()
            .chain(other)
            .filter_map(|column| {
                let height = supported(column)?;
                let point = points[vision_probe_index(row, column)];
                Some(Vec3::new(point[0], point[1], height))
            })
            .take(4)
            .collect()
    }

    /// Surveyed alternatives with the old chord preference kept as advisory
    /// metadata. Prefer forward Unknown openings, but retain away-facing Unknown.
    pub fn covered_route_opening_candidates(
        &self,
        now: Instant,
        actual: WorldPosition,
        facing: f32,
        anchor: WorldPosition,
        points: &[Vec3],
    ) -> Vec<(Vec3, bool)> {
        if !self
            .assess_covered_route(now, actual, facing, anchor, points)
            .is_some_and(RouteVisionEvidence::has_adverse_support)
        {
            return Vec::new();
        }
        let Some(forward) = points
            .iter()
            .find(|point| point.distance(anchor.point) > 0.5)
        else {
            return Vec::new();
        };
        let origin = anchor.point;
        let (dx, dy) = (forward.x - origin.x, forward.y - origin.y);
        self.verified_opening_candidates_toward(*points.last().unwrap_or(forward))
            .into_iter()
            .filter_map(|via| {
                (via.distance(origin) > 0.5
                    && self
                        .assess_covered_route(now, actual, facing, anchor, &[origin, via])
                        .is_some_and(|evidence| {
                            evidence.supported > 0 && !evidence.has_adverse_support()
                        }))
                .then_some((via, (via.x - origin.x) * dx + (via.y - origin.y) * dy > 0.))
            })
            .collect()
    }

    /// Legacy forward-only advisory choice; topology-aware planning uses the
    /// candidate list and may accept an away-facing connected detour.
    pub fn covered_route_opening(
        &self,
        now: Instant,
        actual: WorldPosition,
        facing: f32,
        anchor: WorldPosition,
        points: &[Vec3],
    ) -> Option<Vec3> {
        self.covered_route_opening_candidates(now, actual, facing, anchor, points)
            .into_iter()
            .find_map(|(point, forward)| forward.then_some(point))
    }

    fn assess_world_route(
        &self,
        current: WorldPosition,
        points: &[Vec3],
        rows: usize,
    ) -> Option<RouteVisionEvidence> {
        let mut evidence = RouteVisionEvidence::default();
        let mut visited = [[false; VISION_COLUMNS]; VISION_ROWS];
        let mut start = current.point;
        let mut offset = ROUTE_SAMPLE_RADII[0];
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
            while remaining >= offset && evidence.sample_count() < ROUTE_SAMPLE_RADII.len() {
                let sample = start.step_towards(end, offset);
                let cell = self.fan_cell(sample, rows).and_then(|(row, column)| {
                    let already_seen = std::mem::replace(&mut visited[row][column], true);
                    (!already_seen).then_some((row, column))
                });
                if let Some((row, column)) = cell
                    && row < NEAR_VISION_ROWS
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
                    (self.cells[row][column], self.advisory_height(row, column))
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
                let index = evidence.sample_count();
                if index == ROUTE_SAMPLE_RADII.len() {
                    break;
                }
                offset = ROUTE_SAMPLE_RADII[index] - ROUTE_SAMPLE_RADII[index - 1];
            }
            if evidence.sample_count() == ROUTE_SAMPLE_RADII.len() {
                break;
            }
            offset -= remaining;
            start = end;
        }
        (evidence.sample_count() > 0).then_some(evidence)
    }

    fn fan_cell(&self, point: Vec3, rows: usize) -> Option<(usize, usize)> {
        let dx = point.x - self.origin.point.x;
        let dy = point.y - self.origin.point.y;
        let distance = dx.hypot(dy);
        let half_fov = VISION_FOV_DEGREES.to_radians() / 2.0;
        let bearing = (dy.atan2(dx) - self.facing + std::f32::consts::PI)
            .rem_euclid(std::f32::consts::TAU)
            - std::f32::consts::PI;
        if !distance.is_finite()
            || !(0.125..=VISION_RANGE_YARDS).contains(&distance)
            || !bearing.is_finite()
            || bearing.abs() > half_fov + 1e-5
        {
            return None;
        }
        // Nearest sampled cell within explicit radial and angular extents.
        // The transition gap is unknown, not extrapolated near or far.
        let (first, last, step_origin) = if distance <= VISION_NEAR_RANGE_YARDS {
            (0, NEAR_VISION_ROWS, -90.)
        } else if distance >= 13.5 && rows == VISION_ROWS {
            (NEAR_VISION_ROWS, VISION_ROWS, -85.)
        } else {
            return None;
        };
        let row = (first..last).min_by(|&a, &b| {
            (radius(a) - distance)
                .abs()
                .total_cmp(&(radius(b) - distance).abs())
        })?;
        let count = vision_row_columns(row);
        let column = ((bearing.to_degrees() - step_origin) / 10.)
            .round()
            .clamp(0., (count - 1) as f32) as usize;
        Some((row, column))
    }

    // Positive mesh support remains useful to advisory ranking. Static body
    // checks and obstacle history read ground_heights directly and never use
    // this fallback. An attempted but unverified contact has an Unknown cell.
    fn advisory_height(&self, row: usize, column: usize) -> Option<f32> {
        self.ground_heights[row][column].or(self.mesh_heights[row][column])
    }

    // Verified near samples use contact Z. Retain the independent MMAP plane
    // in surface_anchor_z for diagnostics and mesh continuity.
    fn near_height_anchor(&self) -> f32 {
        self.physical_anchor_z
            .or(self.surface_anchor_z)
            .unwrap_or(self.origin.point.z)
    }

    /// Ground support metrics remain separate from static body clearance.
    pub(crate) fn refresh_support_clearance(&mut self) {
        let clearance = |column: usize| {
            (0..NEAR_VISION_ROWS)
                .take_while(|&row| self.cells[row][column] == VisionCell::Clear)
                .last()
                .map_or(0., radius)
        };
        self.center_clearance_yards = CENTER_COLUMNS
            .clone()
            .map(clearance)
            .fold(VISION_NEAR_RANGE_YARDS, f32::min);
        // Fan columns increase counterclockwise in world XY.
        self.right_clearance_yards = (0..*CENTER_COLUMNS.start())
            .map(clearance)
            .fold(0., f32::max);
        self.left_clearance_yards = (*CENTER_COLUMNS.end() + 1..VISION_COLUMNS)
            .map(clearance)
            .fold(0., f32::max);
    }

    pub fn is_fresh(&self, now: Instant, current: WorldPosition, facing: f32) -> bool {
        self.geometry_scope_matches(now, current, facing)
            && self
                .assets
                .as_ref()
                .is_some_and(crate::VisionAssetEvidence::current)
    }

    /// Spatial and chronological compatibility only; without the exact
    /// asset proof this must not be used as the advisory freshness decision.
    pub fn geometry_scope_matches(
        &self,
        now: Instant,
        current: WorldPosition,
        facing: f32,
    ) -> bool {
        let facing_delta = (facing - self.facing + std::f32::consts::PI)
            .rem_euclid(std::f32::consts::TAU)
            - std::f32::consts::PI;
        now >= self.sampled_at
            && current.map == self.origin.map
            && current.point.is_finite()
            && self.origin.point.is_finite()
            && current.point == self.origin.point
            && facing_delta.is_finite()
            && facing_delta.abs() <= VISION_MAX_FACING_DELTA
    }

    /// Input includes an origin grounding observation, then exactly
    /// Near samples followed by independent far samples. An unverified origin (e.g. airborne, missing tile or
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
            Some(height)
                if verified_contact_z.is_some_and(|contact| {
                    crate::vmap::FloorCache::contact_matches_pose(contact, origin.point)
                        && (height - contact).abs() <= crate::vmap::FLOOR_MATCH_YARDS
                }) =>
            {
                (Some(height), VisionOriginSupport::VerifiedContact)
            }
            Some(height) if (height - origin.point.z).abs() <= VISION_ORIGIN_GROUND_TOLERANCE => {
                (Some(height), VisionOriginSupport::Navmesh)
            }
            Some(_) => (None, VisionOriginSupport::OffsetUnverified),
        };
        if let Some(origin_height) = origin_height {
            // A sampled polygon and an unavailable/ambiguous observation are
            // distinct. Share the same observation decoder across both layouts.
            let support = |surface: &SurfaceObservation| {
                if !surface.available {
                    (VisionCell::Unknown, None)
                } else if let Some(height) = observed_ground_height(surface) {
                    (VisionCell::Clear, Some(height))
                } else if surface.selected.is_some()
                    || surface.truncated
                    || surface.candidate_count > 0
                {
                    (VisionCell::Unknown, None)
                } else {
                    (VisionCell::Blocked, None)
                }
            };
            for column in 0..VISION_COLUMNS {
                let mut previous = Some(origin_height);
                for row in 0..NEAR_VISION_ROWS {
                    let Some(previous_height) = previous else {
                        cells[row][column] = VisionCell::Occluded;
                        continue;
                    };
                    let (mut cell, mut next) = support(&surfaces[vision_probe_index(row, column)]);
                    if let Some(height) = next {
                        let delta = height - previous_height;
                        if delta.abs() > max_floor_delta {
                            if CENTER_COLUMNS.contains(&column) && delta < -max_floor_delta {
                                drop_ahead = true;
                            }
                            cell = VisionCell::UnsafeDrop;
                            next = None;
                        }
                    }
                    cells[row][column] = cell;
                    ground_heights[row][column] = next;
                    previous = next;
                }
            }
            // Far points provide independent support and height observations.
            // No grade, ledge, connecting passage, or visibility is inferred
            // across sparse unsampled spans, including the near/far transition.
            for row in NEAR_VISION_ROWS..VISION_ROWS {
                for column in 0..VISION_FAR_COLUMNS {
                    let (cell, height) = support(&surfaces[vision_probe_index(row, column)]);
                    cells[row][column] = cell;
                    ground_heights[row][column] = height;
                }
            }
        }
        let mut frame = Self {
            surface_anchor_z: origin_height,
            physical_anchor_z: verified_contact_z
                .filter(|_| origin_support == VisionOriginSupport::VerifiedContact),
            origin_support,
            origin,
            facing,
            sampled_at,
            assets: None,
            center_clearance_yards: 0.,
            left_clearance_yards: 0.,
            right_clearance_yards: 0.,
            cells,
            ground_heights,
            mesh_heights: ground_heights,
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
/// Sparse world-space supplemental mask. No actor heading mutation.
pub(crate) fn supplemental_vision_mask(
    current: WorldPosition,
    destination: Vec3,
    exclude: &dyn Fn(Vec3) -> bool,
) -> Option<(f32, Vec<bool>)> {
    let facing = current.orientation + std::f32::consts::PI;
    let points = local_vision_points(current, facing)?;
    let mut selected = vec![false; points.len()];
    selected[0] = true;
    let dx = destination.x - current.point.x;
    let dy = destination.y - current.point.y;
    let target_offset = if dx.hypot(dy) > 0.05 {
        (dy.atan2(dx) - facing + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU)
            - std::f32::consts::PI
    } else {
        0.
    };
    let rear = if target_offset.abs() <= std::f32::consts::FRAC_PI_2 {
        ((target_offset.to_degrees() + 90.) / 10.)
            .round()
            .clamp(1., 17.) as usize
    } else {
        9
    };
    // Side clusters and one goal-relevant rear cluster. No new radii,
    // no full rear fan, and no second sweep on an unchanged attempt.
    for center in [1, 17, rear] {
        for column in center - 1..=center + 1 {
            for (row, radius) in VISION_NEAR_RADII.iter().enumerate() {
                if *radius > 6. {
                    break;
                }
                let index = vision_probe_index(row, column);
                let point = points[index];
                if exclude(Vec3::new(point[0], point[1], point[2])) {
                    break;
                }
                selected[index] = true;
            }
        }
    }
    Some((facing, selected))
}

pub(crate) fn local_vision_points(
    origin: WorldPosition,
    facing: f32,
) -> Option<[[f32; 3]; VISION_PROBE_COUNT]> {
    if !origin.point.is_finite() || !facing.is_finite() {
        return None;
    }
    let origin = [origin.point.x, origin.point.y, origin.point.z];
    let mut points = [origin; VISION_PROBE_COUNT];
    for row in 0..VISION_ROWS {
        for column in 0..vision_row_columns(row) {
            let distance = radius(row);
            let angle = facing + angle_offset(row, column);
            points[vision_probe_index(row, column)] = [
                origin[0] + angle.cos() * distance,
                origin[1] + angle.sin() * distance,
                origin[2],
            ];
        }
    }
    Some(points)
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

    fn fixture_asset_frame(mut frame: LocalVisionFrame) -> LocalVisionFrame {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let id = crate::terrain::asset_identity(&path).unwrap();
        frame.assets = crate::VisionAssetEvidence::from_exact_assets([(path, id)]);
        frame
    }

    fn frame(surfaces: &[SurfaceObservation]) -> LocalVisionFrame {
        fixture_asset_frame(
            LocalVisionFrame::from_observations(origin(), 0., Instant::now(), surfaces, 2.5, None)
                .unwrap(),
        )
    }

    fn fan_index(row: usize, column: usize) -> usize {
        vision_probe_index(row, column)
    }

    #[test]
    fn far_support_advice_does_not_authorize_or_blacklist_a_direction() {
        let mut survey = frame(&vec![observe(Some(5.), true); VISION_PROBE_COUNT]);
        for row in 0..OPENING_ROWS {
            survey.static_clearance[row] = [StaticClearance::Clear; VISION_COLUMNS];
        }
        let o = survey.origin.point;
        let point = |angle: f32, radius: f32| {
            Vec3::new(
                o.x + radius * angle.to_radians().cos(),
                o.y + radius * angle.to_radians().sin(),
                o.z,
            )
        };
        let right = point(-25., 28.);
        let left = point(25., 28.);
        assert!(!survey.far_support_gap_near_route(&[o, right]));
        assert_eq!(survey.far_continuation_candidates(right).len(), 4);
        assert!(survey.far_continuation_candidates(right)[0].y > o.y);
        assert!(survey.far_continuation_candidates(left)[0].y < o.y);
        // A missing/unknown far return is not an adverse observation, but a
        // loaded unsupported cell can trigger optional corridor inspection.
        let row = NEAR_VISION_ROWS + 4;
        survey.cells[row][6] = VisionCell::Unknown;
        survey.ground_heights[row][6] = None;
        assert!(!survey.far_support_gap_near_route(&[o, right]));
        survey.cells[row][6] = VisionCell::Blocked;
        assert!(survey.far_support_gap_near_route(&[o, right]));
        assert!(!survey.verified_heading_blocked(-25_f32.to_radians()));
        assert!(survey.far_continuation_candidates(right).iter().all(|p| {
            let (r, c) = survey.fan_cell(*p, VISION_ROWS).unwrap();
            survey.static_clearance[r][c] == StaticClearance::Unknown
        }));
        // No independent near body prefix, no deeper point.
        survey
            .static_clearance
            .fill([StaticClearance::Unknown; VISION_COLUMNS]);
        assert!(survey.far_continuation_candidates(right).is_empty());
    }

    #[test]
    fn supplemental_mask_reserves_bounded_rear_stairs_after_side_rejection() {
        let current = origin();
        let goal = Vec3::new(current.point.x + 30., current.point.y, current.point.z + 8.);
        let (axis, full) = supplemental_vision_mask(current, goal, &|_| false).unwrap();
        assert_eq!(current.orientation, 0.);
        assert_eq!(axis, std::f32::consts::PI);
        assert_eq!(full.iter().filter(|&&selected| selected).count(), 73);
        // Both previously proven side branches are excluded at unchanged
        // pose/floor. Rear support remains available without fake actor yaw.
        let (_, rear) = supplemental_vision_mask(current, goal, &|point| {
            (point.y - current.point.y).abs() > (point.x - current.point.x).abs()
        })
        .unwrap();
        assert_eq!(rear.iter().filter(|&&selected| selected).count(), 25);
        let mut observations = vec![observe(None, false); VISION_PROBE_COUNT];
        observations[0] = observe(Some(current.point.z), true);
        for row in 0..NEAR_VISION_ROWS {
            for column in 0..VISION_COLUMNS {
                let index = fan_index(row, column);
                if rear[index] {
                    observations[index] = observe(Some(current.point.z + radius(row) * 0.25), true);
                }
            }
        }
        let verified = |observations: &[SurfaceObservation]| {
            let mut survey = LocalVisionFrame::from_observations(
                current,
                axis,
                Instant::now(),
                observations,
                2.5,
                None,
            )
            .unwrap();
            for row in 0..NEAR_VISION_ROWS {
                for column in 0..VISION_COLUMNS {
                    if survey.cells[row][column] == VisionCell::Clear {
                        survey.static_clearance[row][column] = StaticClearance::Clear;
                    }
                }
            }
            survey
        };
        let survey = verified(&observations);
        let selected = survey.verified_opening_candidates_toward(goal);
        assert!(!selected.is_empty() && selected.len() <= 4);
        assert!(selected[0].x < current.point.x && selected[0].z > current.point.z + 1.);
        assert_eq!(survey.origin.orientation, current.orientation);
        // Unknown or unsafe elevation before the first useful opening
        // invalidates all of these rear hints; no guessed floor.
        for column in 8..=10 {
            observations[fan_index(1, column)] = observe(Some(current.point.z - 8.), true);
        }
        assert!(
            verified(&observations)
                .verified_opening_candidates_toward(goal)
                .is_empty()
        );
        for column in 8..=10 {
            observations[fan_index(1, column)] = observe(None, false);
        }
        assert!(
            verified(&observations)
                .verified_opening_candidates_toward(goal)
                .is_empty()
        );
    }

    #[test]
    fn covered_route_uses_actual_freshness_and_far_support_not_far_static_clearance() {
        let survey = frame(&vec![observe(Some(5.), true); VISION_PROBE_COUNT]);
        let mut survey = survey;
        let actual = survey.origin;
        let now = survey.sampled_at;
        let anchor = WorldPosition {
            point: Vec3::new(actual.point.x + 8., actual.point.y, 5.),
            ..actual
        };
        let goal = Vec3::new(actual.point.x + 18., actual.point.y, 5.);
        // Even a malformed far static value cannot become an action claim.
        survey.static_clearance[NEAR_VISION_ROWS..]
            .fill([StaticClearance::Blocked; VISION_COLUMNS]);
        assert!(!survey.is_fresh(now, anchor, survey.facing));
        let evidence = survey
            .assess_covered_route(now, actual, survey.facing, anchor, &[anchor.point, goal])
            .unwrap();
        assert!(evidence.supported > 0);
        assert_eq!(evidence.static_blocked, 0);
        let stale = WorldPosition {
            point: Vec3::new(actual.point.x + 4., actual.point.y, 5.),
            ..actual
        };
        assert!(
            survey
                .assess_covered_route(now, stale, survey.facing, anchor, &[goal])
                .is_none()
        );
        let wrong_floor = WorldPosition {
            point: Vec3::new(anchor.point.x, anchor.point.y, 10.),
            ..anchor
        };
        assert!(
            survey
                .assess_covered_route(now, actual, survey.facing, wrong_floor, &[goal])
                .is_none()
        );
    }

    #[test]
    fn successive_covered_wall_observations_rank_distinct_positive_side_openings() {
        let origin = origin();
        for (start_x, side) in [(origin.point.x, -1.), (origin.point.x + 12., 1.)] {
            let actual = WorldPosition {
                point: Vec3::new(start_x, origin.point.y, 5.),
                ..origin
            };
            let now = Instant::now();
            let mut survey = fixture_asset_frame(
                LocalVisionFrame::from_observations(
                    actual,
                    0.,
                    now,
                    &vec![observe(Some(5.), true); VISION_PROBE_COUNT],
                    2.5,
                    None,
                )
                .unwrap(),
            );
            let center = VISION_COLUMNS / 2;
            for row in 0..NEAR_VISION_ROWS {
                for col in 0..VISION_COLUMNS {
                    let on_open_side = if side < 0. {
                        col < center - 1
                    } else {
                        col > center
                    };
                    survey.static_clearance[row][col] = if on_open_side {
                        StaticClearance::Clear
                    } else {
                        StaticClearance::Blocked
                    };
                }
            }
            let goal = Vec3::new(actual.point.x + 8., actual.point.y, 5.);
            let via = survey
                .covered_route_opening(now, actual, 0., actual, &[actual.point, goal])
                .expect("distinct surveyed clear side rather than blocked direction");
            assert!(side * (via.y - actual.point.y) > 0.);
            assert!(
                survey
                    .assess_covered_route(now, actual, 0., actual, &[actual.point, goal])
                    .unwrap()
                    .has_adverse_support()
            );
        }
    }

    #[test]
    fn elevation_transition_reserves_one_of_four_distinct_openings() {
        for sign in [-1., 1.] {
            let mut observations = vec![observe(Some(5.), true); VISION_PROBE_COUNT];
            // The vertical approach lies at +70 degrees, beyond all four
            // fixed side openings, and away from the target's horizontal chord.
            for row in 0..NEAR_VISION_ROWS {
                for ray in [15, 16, 17] {
                    observations[fan_index(row, ray)] =
                        observe(Some(5. + sign * radius(row) * 0.25), true);
                }
            }
            let mut survey = frame(&observations);
            for row in 0..NEAR_VISION_ROWS {
                for ray in 0..VISION_COLUMNS {
                    survey.static_clearance[row][ray] = StaticClearance::Clear;
                }
            }
            assert_eq!(survey.ranked_verified_openings().len(), 4);
            assert!(
                survey
                    .verified_opening_candidates()
                    .iter()
                    .all(|point| (point.z - 5.).abs() <= 1.)
            );
            let goal = Vec3::new(origin().point.x - 20., origin().point.y, 5. + sign * 8.);
            let selected = survey.verified_opening_candidates_toward(goal);
            assert_eq!(selected.len(), 4);
            assert!(sign * (selected[0].z - 5.) > 1.);
            assert!(selected[0].y > origin().point.y);
            let directly_vertical = Vec3::new(origin().point.x, origin().point.y, goal.z);
            assert_eq!(
                selected,
                survey.verified_opening_candidates_toward(directly_vertical)
            );
            for ray in [15, 16, 17] {
                survey.static_clearance[1][ray] = StaticClearance::Unknown;
            }
            assert!(
                survey
                    .verified_opening_candidates_toward(goal)
                    .iter()
                    .all(|point| (point.z - 5.).abs() <= 1.)
            );
        }
    }

    #[test]
    fn connected_corridors_describe_bounded_ascending_and_descending_observations() {
        for direction in [-1., 1.] {
            let mut observations = vec![observe(Some(5.), true); VISION_PROBE_COUNT];
            for row in 0..VISION_ROWS {
                for column in 0..vision_row_columns(row) {
                    observations[fan_index(row, column)] =
                        observe(Some(5. + direction * radius(row) * 0.25), true);
                }
            }
            let mut survey = frame(&observations);
            assert!(survey.ranked_connected_corridors().is_empty());
            // Simulate the sampler's independent positive per-ray clearance.
            // This tests hint construction, not physical slope/VMAP proof.
            for row in 0..NEAR_VISION_ROWS {
                for column in [8, 9] {
                    survey.static_clearance[row][column] = StaticClearance::Clear;
                }
            }
            let hints = survey.ranked_connected_corridors();
            assert!(!hints.is_empty());
            assert!(hints.len() <= 4);
            for hint in hints {
                assert!(hint.depth_yards <= VISION_NEAR_RANGE_YARDS);
                assert!(hint.left_angle < hint.right_angle);
                assert!(hint.samples.len() >= OPENING_ROWS);
                assert!(
                    hint.samples
                        .windows(2)
                        .all(|pair| direction * (pair[1].z - pair[0].z) > 0.)
                );
                assert!(hint.max_height > hint.min_height);
            }
            survey.static_clearance[1][8] = StaticClearance::Unknown;
            assert!(survey.ranked_connected_corridors().is_empty());
        }
    }

    #[test]
    fn reported_sides_match_physical_heading_without_reordering_columns() {
        let mut survey = frame(&vec![
            observe(Some(origin().point.z), true);
            VISION_PROBE_COUNT
        ]);
        for row in 0..NEAR_VISION_ROWS {
            for col in 0..VISION_COLUMNS {
                if col > VISION_COLUMNS / 2 && radius(row) > 2. {
                    survey.cells[row][col] = VisionCell::Unknown;
                }
            }
        }
        for facing in [-std::f32::consts::FRAC_PI_2, std::f32::consts::FRAC_PI_2] {
            survey.facing = facing;
            survey.refresh_support_clearance();
            assert_eq!(
                (survey.left_clearance_yards, survey.right_clearance_yards),
                (2., 12.)
            );
            let rays = survey.directional_evidence();
            assert!(rays[0].heading < facing && rays[VISION_COLUMNS - 1].heading > facing);
        }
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
        assert!(
            supported.ranked_verified_openings().is_empty(),
            "body clearance alone cannot turn an offset mesh into physical support"
        );
        for heights in supported.ground_heights.iter_mut().take(NEAR_VISION_ROWS) {
            heights.fill(Some(pose.point.z));
        }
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
            evidence.assess(Instant::now(), 2.5),
            LocalRouteAssessment::Unknown
        );
        // Loaded tile with no supported polygon is known blocked, distinct
        // from an unavailable tile and never counted as clearance.
        evidence.points[1].available = true;
        assert_eq!(
            evidence.assess(Instant::now(), 2.5),
            LocalRouteAssessment::Blocked
        );
        support[1] = Some(0.);
        assert_eq!(
            sample(&support).assess(Instant::now(), 2.5),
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
            sample(&discontinuity).assess(Instant::now(), 2.5),
            LocalRouteAssessment::UnsafeDrop
        );
    }

    #[test]
    fn polar_fan_is_bounded_forward_and_deterministic() {
        let position = origin();
        let fan = local_vision_points(position, 0.).unwrap();
        assert_eq!(fan.len(), 354);
        assert_eq!(fan.len(), VISION_PROBE_COUNT);
        assert_eq!(fan[0], [20., -10., 5.]);
        assert_eq!(local_vision_points(position, 0.).unwrap(), fan);
        for row in 0..VISION_ROWS {
            for column in 0..vision_row_columns(row) {
                let p = fan[fan_index(row, column)];
                let (x, y) = (p[0] - position.point.x, p[1] - position.point.y);
                assert!((x.hypot(y) - radius(row)).abs() < 0.001);
                assert!((y.atan2(x) - angle_offset(row, column)).abs() < 0.001);
                assert_eq!(p[2], position.point.z);
            }
        }
        assert_eq!(fan[fan_index(0, 9)], [20.25, -10., 5.]);
        assert_eq!(fan[fan_index(0, 0)], [20., -10.25, 5.]);
        assert_eq!(fan[fan_index(0, 18)], [20., -9.75, 5.]);
        assert_eq!(VISION_RANGE_YARDS, 40.);
        assert_eq!(VISION_NEAR_RANGE_YARDS, 12.);
        let outer = fan[fan_index(VISION_ROWS - 1, 0)];
        let x = outer[0] - position.point.x;
        let y = outer[1] - position.point.y;
        assert!((x.hypot(y) - 40.).abs() < 0.001);
        assert!((y.atan2(x).to_degrees() + 85.).abs() < 0.001);
        let rotated = local_vision_points(position, std::f32::consts::FRAC_PI_2).unwrap();
        assert!(
            rotated[1..]
                .iter()
                .all(|p| p[1] >= position.point.y - 0.001)
        );
        assert!(local_vision_points(position, f32::NAN).is_none());
    }

    #[test]
    fn exact_subyard_front_and_side_evidence_and_short_corner() {
        let mut survey = frame(&vec![observe(Some(5.), true); VISION_PROBE_COUNT]);
        for column in [0, 9, 18] {
            survey.static_clearance[0][column] = StaticClearance::Blocked;
        }
        let directions = survey.directional_evidence();
        for column in [0, 9, 18] {
            assert_eq!(
                directions[column].reason,
                VisionDirectionalReason::StaticObstruction
            );
            assert_eq!(directions[column].checked_depth_yards, 0.);
            assert_eq!(directions[column].heading, angle_offset(0, column));
        }
        assert!(survey.verified_center_blocked());
        // Two adjacent rays have a short, supported corner. Do not require
        // five or ten yards, nor infer static proof beyond the last sample.
        for row in 0..3 {
            for column in [12, 13] {
                survey.static_clearance[row][column] = StaticClearance::Clear;
            }
        }
        let opening = survey.ranked_verified_openings().first().copied().unwrap();
        assert!((opening.distance(survey.origin.point) - 1.).abs() < 0.001);
        let corridor = survey
            .ranked_connected_corridors()
            .first()
            .cloned()
            .unwrap();
        assert_eq!(corridor.depth_yards, 1.);
        assert_eq!(corridor.samples.len(), 3);
        let side = survey.directional_evidence()[12];
        assert_eq!(side.checked_depth_yards, 1.);
        assert_eq!(side.reason, VisionDirectionalReason::Unknown);
        survey.cells[1][12] = VisionCell::UnsafeDrop;
        assert!(survey.ranked_verified_openings().is_empty());
        assert_eq!(
            survey.directional_evidence()[12].reason,
            VisionDirectionalReason::UnsafeElevation
        );
    }

    #[test]
    fn nonuniform_world_lookup_preserves_coverage_gap_and_unused_far_column() {
        let survey = frame(&vec![observe(Some(5.), true); VISION_PROBE_COUNT]);
        let world = |distance: f32, angle: f32| {
            let angle = angle.to_radians();
            Vec3::new(
                survey.origin.point.x + distance * angle.cos(),
                survey.origin.point.y + distance * angle.sin(),
                survey.origin.point.z,
            )
        };
        assert_eq!(survey.fan_cell(world(0.25, 0.), VISION_ROWS), Some((0, 9)));
        assert_eq!(survey.fan_cell(world(0.5, -90.), VISION_ROWS), Some((1, 0)));
        assert_eq!(survey.fan_cell(world(0.5, 90.), VISION_ROWS), Some((1, 18)));
        assert_eq!(survey.fan_cell(world(8., 0.), VISION_ROWS), Some((8, 9)));
        assert_eq!(survey.fan_cell(world(12.5, 0.), VISION_ROWS), None);
        assert_eq!(
            survey.fan_cell(world(15., -85.), VISION_ROWS),
            Some((11, 0))
        );
        assert_eq!(
            survey.fan_cell(world(15., 85.), VISION_ROWS),
            Some((11, 17))
        );
        assert_eq!(survey.fan_cell(world(15., 85.), NEAR_VISION_ROWS), None);
        assert_eq!(survey.fan_cell(world(41., 0.), VISION_ROWS), None);
        assert_eq!(survey.fan_cell(world(0.05, 0.), VISION_ROWS), None);
        assert_eq!(survey.fan_cell(world(1., 100.), VISION_ROWS), None);
        for row in NEAR_VISION_ROWS..VISION_ROWS {
            assert_eq!(survey.cells[row][VISION_FAR_COLUMNS], VisionCell::Unknown);
            assert_eq!(survey.ground_heights[row][VISION_FAR_COLUMNS], None);
            assert!(
                survey.static_clearance[row]
                    .iter()
                    .all(|&c| c == StaticClearance::Unknown)
            );
        }
    }

    #[test]
    fn far_obstacle_and_drop_preview_do_not_replace_local_actionable_evidence() {
        let center = *CENTER_COLUMNS.start();
        let row = VISION_ROWS - 2;
        let mut surfaces = vec![observe(Some(5.), true); VISION_PROBE_COUNT];
        surfaces[fan_index(row, center)] = observe(None, true);
        let far_block = frame(&surfaces);
        assert_eq!(far_block.cells[row][center], VisionCell::Blocked);
        assert_eq!(far_block.cells[row + 1][center], VisionCell::Clear);
        assert_eq!(far_block.center_clearance_yards, VISION_NEAR_RANGE_YARDS);
        assert!(!far_block.verified_center_blocked());
        assert!(far_block.preferred_opening().is_none());
        surfaces[fan_index(row, center)] = observe(Some(0.), true);
        let far_drop = frame(&surfaces);
        assert_eq!(far_drop.cells[row][center], VisionCell::Clear);
        assert_eq!(far_drop.ground_heights[row][center], Some(0.));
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
    fn sparse_far_rise_and_fall_report_height_not_unsafe_grade() {
        for direction in [-1., 1.] {
            let mut observations = vec![observe(Some(5.), true); VISION_PROBE_COUNT];
            let ray = 8;
            for row in NEAR_VISION_ROWS..VISION_ROWS {
                observations[fan_index(row, ray)] =
                    observe(Some(5. + direction * radius(row)), true);
            }
            let survey = frame(&observations);
            for row in NEAR_VISION_ROWS..VISION_ROWS {
                assert_eq!(survey.cells[row][ray], VisionCell::Clear);
                assert_eq!(
                    survey.ground_heights[row][ray],
                    Some(5. + direction * radius(row))
                );
                assert_eq!(survey.static_clearance[row][ray], StaticClearance::Unknown);
            }
            assert!(!survey.drop_ahead);
            // A close actual sampled discontinuity remains adverse.
            observations[fan_index(1, 9)] = observe(Some(5. - 3.), true);
            let ledge = frame(&observations);
            assert!(ledge.drop_ahead);
            assert_eq!(ledge.cells[1][9], VisionCell::UnsafeDrop);
            assert_eq!(ledge.cells[2][9], VisionCell::Occluded);
            observations[fan_index(NEAR_VISION_ROWS + 1, ray)] = observe(None, false);
            let missing = frame(&observations);
            assert_eq!(
                missing.cells[NEAR_VISION_ROWS + 1][ray],
                VisionCell::Unknown
            );
            assert_eq!(missing.cells[NEAR_VISION_ROWS + 2][ray], VisionCell::Clear);
        }
    }

    #[test]
    fn cached_frame_obstruction_stays_on_its_observed_world_heading() {
        let mut surfaces = vec![observe(Some(5.), true); VISION_PROBE_COUNT];
        surfaces[fan_index(0, VISION_COLUMNS / 2)] = observe(None, true);
        let mut survey = frame(&surfaces);
        assert!(survey.verified_center_blocked());
        assert!(survey.verified_heading_blocked(0.));
        assert!(!survey.verified_heading_blocked(20_f32.to_radians()));
        assert!(!survey.verified_heading_blocked(40_f32.to_radians()));
        assert!(!survey.verified_heading_blocked(f32::NAN));
        // The new heading actually becomes blocked only on its observed ray.
        survey.static_clearance[0][VISION_COLUMNS / 2 + 2] = StaticClearance::Blocked;
        assert!(survey.verified_heading_blocked(20_f32.to_radians()));
        assert!(survey.verified_heading_blocked((-340_f32).to_radians()));
        survey.static_clearance[0][VISION_COLUMNS / 2 + 2] = StaticClearance::Unknown;
        survey.cells[0][VISION_COLUMNS / 2 + 2] = VisionCell::Unknown;
        assert!(!survey.verified_heading_blocked(20_f32.to_radians()));
    }

    #[test]
    fn unrelated_center_drop_does_not_discard_verified_side_corridors() {
        let mut surfaces = vec![observe(Some(5.), true); VISION_PROBE_COUNT];
        let verified = |surfaces: &[SurfaceObservation]| {
            let mut survey = frame(surfaces);
            for row in 0..NEAR_VISION_ROWS {
                for column in 0..VISION_COLUMNS {
                    if survey.cells[row][column] == VisionCell::Clear {
                        survey.static_clearance[row][column] = StaticClearance::Clear;
                    }
                }
            }
            survey
        };
        let baseline = verified(&surfaces);
        assert_eq!(baseline.ranked_verified_openings().len(), 4);
        surfaces[fan_index(NEAR_VISION_ROWS - 1, VISION_COLUMNS / 2)] = observe(Some(0.), true);
        let drop = verified(&surfaces);
        assert!(drop.drop_ahead);
        assert_eq!(
            drop.ranked_verified_openings(),
            baseline.ranked_verified_openings()
        );
        assert_eq!(drop.ranked_connected_corridors().len(), 4);
        // An actual drop on each positive side candidate before its minimum
        // verified opening depth rules out those headings, not the clear side.
        for column in VISION_COLUMNS / 2 + 2..=VISION_COLUMNS / 2 + 5 {
            surfaces[fan_index(1, column)] = observe(Some(0.), true);
        }
        let actual_drop = verified(&surfaces);
        assert_eq!(
            actual_drop.cells[1][VISION_COLUMNS / 2 + 3],
            VisionCell::UnsafeDrop
        );
        let openings = actual_drop.ranked_verified_openings();
        assert_eq!(openings.len(), 2);
        assert!(openings.iter().all(|point| point.y < origin().point.y));
        // The observed fall on a particular ray is not converted to clear.
        assert!(
            actual_drop
                .directional_evidence()
                .iter()
                .any(|evidence| { evidence.reason == VisionDirectionalReason::UnsafeElevation })
        );
    }

    #[test]
    fn far_other_floor_cannot_change_a_same_near_support_tie() {
        let mut surfaces = vec![observe(Some(5.), true); VISION_PROBE_COUNT];
        for column in CENTER_COLUMNS.clone() {
            surfaces[fan_index(0, column)] = observe(None, true);
        }
        let baseline = frame(&surfaces).ranked_openings();
        assert_eq!(baseline.len(), 4);
        assert!(baseline[0].y > origin().point.y);
        // Distant terrain on a different floor is neither a connected
        // continuation nor evidence of a blocked same-floor continuation.
        for row in NEAR_VISION_ROWS..VISION_ROWS {
            for ray in VISION_COLUMNS / 2 + 1..=VISION_COLUMNS / 2 + 4 {
                surfaces[fan_index(row, ray)] = observe(Some(13.), true);
            }
        }
        let upper = frame(&surfaces);
        assert_eq!(upper.ranked_openings(), baseline);
        assert_eq!(
            upper.cells[NEAR_VISION_ROWS][VISION_COLUMNS / 2 + 3],
            VisionCell::Clear
        );
    }

    #[test]
    fn far_preview_only_breaks_ties_between_equally_supported_near_openings() {
        let mut surfaces = vec![observe(Some(5.), true); VISION_PROBE_COUNT];
        let center = VISION_COLUMNS / 2;
        for column in CENTER_COLUMNS.clone() {
            surfaces[fan_index(0, column)] = observe(None, true);
        }
        for column in [center - 4, center - 3, center - 2] {
            surfaces[fan_index(NEAR_VISION_ROWS + 1, column)] = observe(None, true);
        }
        let preferred = frame(&surfaces).preferred_opening().unwrap();
        assert!(
            preferred.y > origin().point.y,
            "equally supported near openings prefer the longer observed preview"
        );
        assert!((preferred.distance(origin().point) - 6.).abs() < 0.001);

        for column in [center + 3, center + 4] {
            surfaces[fan_index(NEAR_VISION_ROWS - 1, column)] = observe(None, true);
        }
        let preferred = frame(&surfaces).preferred_opening().unwrap();
        assert!(
            preferred.y < origin().point.y,
            "stronger near support wins before distant preview"
        );
        assert!((preferred.distance(origin().point) - 6.).abs() < 0.001);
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
        assert_eq!(baseline.unknown, 8);
        assert!(baseline.has_adverse_support());
        assert_eq!(alternative.supported, ROUTE_SAMPLE_RADII.len());
        assert!(!alternative.has_adverse_support());
        assert!(alternative.preference_over(baseline));
        assert!(!baseline.preference_over(alternative));
        assert!(!alternative.preference_over(alternative));
        assert!(
            f.assess_route(f.sampled_at + Duration::from_secs(2), current, 0., &side)
                .is_some()
        );

        let stacked = [Vec3::new(20., -10., 12.), Vec3::new(35., -10., 12.)];
        let other_floor = f.assess_route(f.sampled_at, current, 0., &stacked).unwrap();
        assert_eq!(other_floor.blocked, 0);
        assert!(other_floor.unknown > 0);
        assert!(!other_floor.has_adverse_support());
        let short = [Vec3::new(21., -10., 5.)];
        let short = f.assess_route(f.sampled_at, current, 0., &short).unwrap();
        assert!(!alternative.preference_over(short));
    }

    #[test]
    fn unprobed_mesh_continuation_remains_advisory_without_becoming_a_contact() {
        let pose = origin();
        let mesh_z = pose.point.z + 0.75;
        let surfaces = vec![observe(Some(mesh_z), true); VISION_PROBE_COUNT];
        let mut survey = LocalVisionFrame::from_observations(
            pose,
            0.,
            Instant::now(),
            &surfaces,
            2.5,
            Some(pose.point.z),
        )
        .unwrap();
        for heights in survey.ground_heights.iter_mut().take(NEAR_VISION_ROWS) {
            heights.fill(None);
        }
        let center = VISION_COLUMNS / 2;
        survey.static_clearance[0][center] = StaticClearance::Blocked;
        for row in 0..4 {
            for col in [center + 3, center + 4] {
                survey.static_clearance[row][col] = StaticClearance::Clear;
                survey.ground_heights[row][col] = Some(pose.point.z);
            }
        }
        let supported = survey
            .supported_continuation_hint(&survey.connected_corridors())
            .unwrap();
        assert_eq!(supported.z, mesh_z, "unprobed hint retains the mesh height");
        assert!(!survey.ranked_verified_openings().contains(&supported));
        assert_eq!(
            survey.static_clearance[4][center + 3],
            StaticClearance::Unknown
        );
        assert_eq!(survey.ground_heights[4][center + 3], None);
        for col in [center + 3, center + 4] {
            survey.cells[4][col] = VisionCell::Unknown;
        }
        assert!(
            survey
                .supported_continuation_hint(&survey.connected_corridors())
                .is_none(),
            "attempted but unverified physical support must not use the advisory fallback"
        );
    }

    #[test]
    fn supported_continuation_reserves_one_advisory_slot_but_never_admits_blocked_ground() {
        let surfaces = vec![observe(Some(5.), true); VISION_PROBE_COUNT];
        let mut survey = frame(&surfaces);
        let center = VISION_COLUMNS / 2;
        survey.static_clearance = [[StaticClearance::Unknown; VISION_COLUMNS]; VISION_ROWS];
        survey.static_clearance[0][center] = StaticClearance::Blocked;
        for row in 0..4 {
            for column in [center + 3, center + 4] {
                survey.static_clearance[row][column] = StaticClearance::Clear;
            }
        }
        let supported = survey
            .supported_continuation_hint(&survey.connected_corridors())
            .expect(
                "same-floor supported body-unknown continuation beyond adjacent checked prefix",
            );
        assert!(
            !survey
                .verified_opening_candidates_toward(survey.origin.point)
                .contains(&supported)
        );
        let selected = survey.planner_opening_candidates_toward(survey.origin.point);
        assert_eq!(selected.first(), Some(&supported));
        assert!(selected.len() <= 4);
        let mut blocked = survey.clone();
        for column in [center + 3, center + 4] {
            blocked.static_clearance[4][column] = StaticClearance::Blocked;
        }
        assert!(
            blocked
                .supported_continuation_hint(&blocked.connected_corridors())
                .is_none()
        );
        for column in [center + 3, center + 4] {
            survey.cells[4][column] = VisionCell::Blocked;
            survey.ground_heights[4][column] = None;
        }
        assert!(
            survey
                .supported_continuation_hint(&survey.connected_corridors())
                .is_none()
        );
    }

    #[test]
    fn observed_corner_requires_two_clear_rays_beyond_the_blocked_edge() {
        let surfaces = vec![observe(Some(5.), true); VISION_PROBE_COUNT];
        let mut survey = frame(&surfaces);
        let center = VISION_COLUMNS / 2;
        survey.static_clearance = [[StaticClearance::Unknown; VISION_COLUMNS]; VISION_ROWS];
        survey.static_clearance[0][center] = StaticClearance::Blocked;
        for row in 0..NEAR_VISION_ROWS {
            for column in [center + 1, center + 2] {
                survey.static_clearance[row][column] = StaticClearance::Clear;
            }
        }
        let corner = survey
            .verified_corner_opening(&survey.connected_corridors())
            .expect("observed clear corridor extends beyond a neighboring body obstruction");
        assert!(survey.verified_opening_direction_depth(corner) >= OPENING_ROWS);
        let ranked = survey.verified_opening_candidates_toward(survey.origin.point);
        assert_eq!(ranked.first(), Some(&corner));
        assert!(ranked.len() <= 4);
        // Same near opening but a known blocked exit: no corner ranking.
        for column in [center + 1, center + 2] {
            survey.static_clearance[NEAR_VISION_ROWS - 1][column] = StaticClearance::Blocked;
        }
        assert!(
            survey
                .verified_corner_opening(&survey.connected_corridors())
                .is_none()
        );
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
        assert_eq!(VISION_PROBE_COUNT, 354);
    }

    #[test]
    fn advisory_fan_distinguishes_missing_tiles_obstacles_and_floor_discontinuity() {
        let mut surfaces = vec![observe(Some(5.), true); VISION_PROBE_COUNT];
        let open = frame(&surfaces);
        assert!(!open.verified_center_blocked());
        assert_eq!(open.center_clearance_yards, VISION_NEAR_RANGE_YARDS);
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
            surfaces[fan_index(row, center)] = observe(Some(5. - radius(row) * 0.5), true);
        }
        let slope = frame(&surfaces);
        assert_eq!(slope.center_clearance_yards, VISION_NEAR_RANGE_YARDS);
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
            surfaces[fan_index(row, VISION_COLUMNS / 2 + 3)] = observe(Some(5.), true);
        }
        assert!(frame(&surfaces).preferred_opening().is_none());

        for row in 0..OPENING_ROWS {
            surfaces[fan_index(row, VISION_COLUMNS / 2 + 4)] = observe(Some(5.), true);
        }
        let point = frame(&surfaces).preferred_opening().unwrap();
        assert!(point.y > origin().point.y);
        assert!((point.distance(origin().point) - 1.).abs() < 0.001);
        assert_eq!(point.z, origin().point.z);

        surfaces[fan_index(1, VISION_COLUMNS / 2 + 4)] = observe(None, false);
        assert!(frame(&surfaces).preferred_opening().is_none());

        surfaces[fan_index(1, VISION_COLUMNS / 2 + 4)] = observe(Some(7.), true);
        assert!(frame(&surfaces).preferred_opening().is_none());
    }

    #[test]
    fn fan_validity_checks_asset_identity_map_position_and_wrapped_facing() {
        let surfaces = vec![observe(Some(5.), true); VISION_PROBE_COUNT];
        let at = Instant::now();
        let mut f = fixture_asset_frame(
            LocalVisionFrame::from_observations(
                origin(),
                std::f32::consts::TAU - 0.1,
                at,
                &surfaces,
                2.5,
                None,
            )
            .unwrap(),
        );
        assert!(f.is_fresh(at + Duration::from_millis(800), origin(), 0.1));
        assert!(f.is_fresh(at + Duration::from_millis(1100), origin(), 0.1));
        assert!(!f.is_fresh(at, origin(), 1.));
        assert!(!f.is_fresh(at, WorldPosition { map: 2, ..origin() }, 0.1));
        let moved = WorldPosition {
            point: Vec3::new(23.1, -10., 5.),
            ..origin()
        };
        assert!(!f.is_fresh(at, moved, 0.1));
        assert!(!f.is_fresh(at, origin(), f32::NAN));
        let path =
            std::env::temp_dir().join(format!("wow-vision-fan-asset-{}", std::process::id()));
        std::fs::write(&path, b"a").unwrap();
        f.assets = crate::VisionAssetEvidence::from_exact_assets([(
            path.clone(),
            crate::terrain::asset_identity(&path).unwrap(),
        )]);
        assert!(f.is_fresh(at, origin(), 0.1));
        std::fs::write(&path, b"changed static asset").unwrap();
        assert!(!f.is_fresh(at, origin(), 0.1));
        f.assets = None;
        assert!(!f.is_fresh(at, origin(), 0.1));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn elapsed_sampling_time_does_not_invalidate_unchanged_geometry() {
        let now = Instant::now();
        let started_at = now - Duration::from_millis(260);
        let evidence = LocalGeometrySample::new(started_at, sample(&[Some(6.0)]).points);
        assert_eq!(evidence.assess(now, 2.0), LocalRouteAssessment::Clear);
    }

    #[test]
    fn invalid_drop_limits_cannot_authorize_movement() {
        let value = sample(&[Some(5.0), Some(1.0)]);
        for invalid in [f32::NAN, f32::INFINITY, -1.0] {
            assert_eq!(
                value.assess(Instant::now(), invalid),
                LocalRouteAssessment::Unknown
            );
        }
    }

    #[test]
    fn changed_local_geometry_asset_does_not_authorize_movement() {
        let mut value = sample(&[Some(2.0), Some(2.0)]);
        let path =
            std::env::temp_dir().join(format!("wow-local-geometry-asset-{}", std::process::id()));
        std::fs::write(&path, b"a").unwrap();
        value.asset_evidence = Some(vec![(
            path.clone(),
            crate::terrain::asset_identity(&path).unwrap(),
        )]);
        assert_eq!(
            value.assess(Instant::now() + Duration::from_secs(2), 2.0),
            LocalRouteAssessment::Clear
        );
        std::fs::write(&path, b"different static asset").unwrap();
        assert_eq!(
            value.assess(Instant::now(), 2.0),
            LocalRouteAssessment::Stale
        );
        std::fs::remove_file(path).unwrap();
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
            hole.assess(Instant::now(), 2.0),
            LocalRouteAssessment::Blocked
        );
        assert_eq!(
            sample(&[Some(5.0), Some(1.0)]).assess(Instant::now(), 2.0),
            LocalRouteAssessment::UnsafeDrop
        );
    }

    #[test]
    fn single_interior_same_floor_polygon_seam_is_bridged_but_holes_stay_blocked() {
        let now = Instant::now();
        let tile = Some([12, 13, 0]);
        let seam = LocalGeometrySample::new(
            now,
            vec![
                LocalSurfaceSample {
                    available: true,
                    height: Some(80.885_86),
                    tile,
                    polygon: Some(1603),
                },
                LocalSurfaceSample {
                    available: true,
                    height: None,
                    tile,
                    polygon: None,
                },
                LocalSurfaceSample {
                    available: true,
                    height: Some(80.848_44),
                    tile,
                    polygon: Some(1598),
                },
            ],
        );
        assert_eq!(seam.assess(now, 2.0), LocalRouteAssessment::Clear);

        // Same polygon on both sides = interior hole, stays Blocked.
        let mut same_poly = seam.clone();
        same_poly.points[2].polygon = Some(1603);
        assert_eq!(same_poly.assess(now, 2.0), LocalRouteAssessment::Blocked);

        // Large height delta across the gap = step/cliff, stays Blocked.
        let mut cliff = seam.clone();
        cliff.points[2].height = Some(82.0);
        assert_eq!(cliff.assess(now, 2.0), LocalRouteAssessment::Blocked);

        // Consecutive missing probes = real gap, stays Blocked.
        let mut wide_gap = seam;
        wide_gap.points.insert(
            2,
            LocalSurfaceSample {
                available: true,
                height: None,
                tile,
                polygon: None,
            },
        );
        assert_eq!(wide_gap.assess(now, 2.0), LocalRouteAssessment::Blocked);
    }
}
