use wow_domain::Vec3;

/// Shortest distance to a finite, closed 3D route segment.
pub fn segment_distance(point: Vec3, start: Vec3, end: Vec3) -> Option<f32> {
    if !point.is_finite() || !start.is_finite() || !end.is_finite() {
        return None;
    }
    let dx = end.x - start.x;
    let dy = end.y - start.y;
    let dz = end.z - start.z;
    let length_squared = dx * dx + dy * dy + dz * dz;
    if !length_squared.is_finite() {
        return None;
    }
    if length_squared == 0. {
        return Some(point.distance(start)).filter(|d| d.is_finite());
    }
    let along = ((point.x - start.x) * dx + (point.y - start.y) * dy + (point.z - start.z) * dz)
        / length_squared;
    if !along.is_finite() {
        return None;
    }
    let along = along.clamp(0., 1.);
    let nearest = Vec3::new(
        start.x + dx * along,
        start.y + dy * along,
        start.z + dz * along,
    );
    Some(point.distance(nearest)).filter(|d| d.is_finite())
}

/// Reject a route that enters a new threat's clearance or moves materially
/// closer to a threat already within clearance of the starting position.
/// The latter allowance lets an already engaged character leave danger.
pub fn route_avoids_threats(
    start: Vec3,
    points: &[Vec3],
    danger: &[Vec3],
    clearance: f32,
    approach_allowance: f32,
) -> bool {
    if !start.is_finite()
        || points.is_empty()
        || points.iter().any(|point| !point.is_finite())
        || !clearance.is_finite()
        || clearance < 0.
        || !approach_allowance.is_finite()
        || approach_allowance < 0.
    {
        return false;
    }
    danger.iter().all(|&threat| {
        let initial = threat.distance(start);
        if !initial.is_finite() {
            return false;
        }
        let minimum = if initial < clearance {
            (initial - approach_allowance).max(0.)
        } else {
            clearance
        };
        std::iter::once(start)
            .chain(points.iter().copied())
            .zip(points.iter().copied())
            .all(|(from, to)| segment_distance(threat, from, to).is_some_and(|d| d >= minimum))
    })
}

pub fn acceptable(score: f32, limit: f32) -> bool {
    score.is_finite() && score <= limit
}
pub fn should_replace(
    current: f32,
    candidate: f32,
    material_improvement: f32,
    immediate_danger: bool,
) -> bool {
    candidate.is_finite()
        && (immediate_danger
            || (current.is_finite()
                && material_improvement.is_finite()
                && candidate < current
                && current - candidate >= material_improvement.max(0.0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_needs_a_valid_candidate_even_in_danger() {
        assert!(!should_replace(10.0, f32::NAN, 1.0, true));
        assert!(!should_replace(10.0, 10.0, 0.0, false));
        assert!(!should_replace(10.0, 11.0, -2.0, false));
        assert!(should_replace(10.0, 9.0, 1.0, false));
        assert!(should_replace(f32::INFINITY, 9.0, 1.0, true));
    }
}
