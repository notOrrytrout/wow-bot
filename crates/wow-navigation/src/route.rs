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
