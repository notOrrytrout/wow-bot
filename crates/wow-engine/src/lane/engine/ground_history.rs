use super::*;

// A movement ID, route revision or new work ID does not change the objective.
// This memory can veto a step, never grant permission or establish arrival.
#[derive(Clone, Copy)]
pub(super) struct GroundHistoryObservation {
    pub(super) provenance: MovementProvenance,
    pub(super) client_time: Option<u32>,
    pub(super) revision: StateRevision,
    pub(super) movement_id: u64,
    pub(super) work_id: u64,
    pub(super) route_revision: u64,
    pub(super) surface: Option<wow_navigation::detour::RouteSurface>,
    pub(super) crossing_eligible: bool,
}

#[derive(Clone, Copy)]
struct ObservedTrailPoint {
    point: Vec3,
    arc: f32,
    observation: Option<GroundHistoryObservation>,
}

impl ObservedTrailPoint {
    fn diagnostic(&self) -> serde_json::Value {
        serde_json::json!({
            "point":self.point,"arc":self.arc,
            "observation":self.observation.map(|o|serde_json::json!({
                "provenance":o.provenance,"client_time":o.client_time,"revision":o.revision,
                "movement_id":o.movement_id,"work_id":o.work_id,"route_revision":o.route_revision,"surface":o.surface,
            }))
        })
    }
}

use wow_navigation::detour::RouteSurface;

// These are the existing history radii; the additional exit margin makes a
// crossing certificate more restrictive, not a wider repeat acceptance.
const REVISIT_RADIUS: f32 = 0.85;
const REVISIT_Z: f32 = 0.6;
const REVISIT_ARC: f32 = 5.;
const CROSSING_EXIT_MARGIN: f32 = 0.15;
const MAX_CROSSINGS: usize = 16;

/// Arc positions of the exact positive executable strip, not raw route tail.
fn checked_strip_arcs(points: &[Vec3]) -> Vec<f32> {
    let mut arcs = vec![0.];
    let mut arc = 0.;
    for edge in points.windows(2) {
        arc += edge[0].distance(edge[1]);
        arcs.push(arc);
    }
    arcs
}

/// A pure veto of a strip returning to its own earlier contact. Reuse the
/// existing crossing certificate's thresholds exactly; never create history.
fn checked_strip_self_returns(points: &[Vec3], arcs: &[f32]) -> bool {
    points.iter().enumerate().skip(1).any(|(index, &point)| {
        points[..index].iter().enumerate().any(|(old, p)| {
            arcs[index] - arcs[old] >= REVISIT_ARC
                && p.distance(point) < REVISIT_RADIUS
                && (p.z - point.z).abs() < REVISIT_Z
        })
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ObservationOutcome {
    New,
    Repeated,
    CertifiedCrossing,
    CertifiedExit,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct CrossingProof {
    points: Vec<Vec3>,
    surfaces: Vec<RouteSurface>,
    plan_identity: u64,
    entry: usize,
    last_overlap: usize,
    exit: usize,
    prior_arcs: Vec<f32>,
    intersection: Vec3,
    prior_edge: [Vec3; 2],
    surface: RouteSurface,
}
#[derive(Clone)]
struct CrossingReservation {
    intersection: Vec3,
    prior_edge: [Vec3; 2],
    surface: RouteSurface,
    completed: bool,
}
#[derive(Clone)]
struct ActiveCrossing {
    proof: CrossingProof,
    movement_id: u64,
    work_id: u64,
    route_revision: Option<u64>,
    index: usize,
    reservation: usize,
}

/// A proper, nonparallel intersection of two actual XY edges. End-point
/// touches, ambiguous directions, and same/reverse parallel paths are not
/// evidence of a different branch.
fn distinct_crossing(a: Vec3, b: Vec3, c: Vec3, d: Vec3) -> Option<Vec3> {
    let (ux, uy) = (b.x - a.x, b.y - a.y);
    let (vx, vy) = (d.x - c.x, d.y - c.y);
    let length_product = (ux * ux + uy * uy) * (vx * vx + vy * vy);
    let dot = ux * vx + uy * vy;
    // A crossing must be between 60 and 120 degrees, not a near retrace.
    if !length_product.is_finite()
        || length_product <= f32::EPSILON
        || dot * dot > 0.25 * length_product
    {
        return None;
    }
    let det = ux * vy - uy * vx;
    if det.abs() <= f32::EPSILON {
        return None;
    }
    let (dx, dy) = (c.x - a.x, c.y - a.y);
    let t = (dx * vy - dy * vx) / det;
    let u = (dx * uy - dy * ux) / det;
    if !(0. < t && t < 1. && 0. < u && u < 1.) {
        return None;
    }
    let z = a.z + (b.z - a.z) * t;
    let old_z = c.z + (d.z - c.z) * u;
    ((z - old_z).abs() < REVISIT_Z).then_some(Vec3::new(a.x + ux * t, a.y + uy * t, z))
}

/// A finite, close parallel span is a retrace even when a different edge
/// crosses properly. Test both travel directions, but do not reject a merely
/// parallel edge outside the existing history corridor.
fn parallel_retrace_overlap(a: Vec3, b: Vec3, c: Vec3, d: Vec3) -> bool {
    let (ux, uy) = (b.x - a.x, b.y - a.y);
    let (vx, vy) = (d.x - c.x, d.y - c.y);
    let vv = vx * vx + vy * vy;
    let product = (ux * ux + uy * uy) * vv;
    let dot = ux * vx + uy * vy;
    // Within 30 degrees of either direction; intermediate oblique approaches
    // are not a parallel retrace merely because they fail the crossing angle.
    if !product.is_finite() || product <= f32::EPSILON || dot * dot < 0.75 * product {
        return false;
    }

    // Restrict the candidate parameter to the finite old XY edge, not its
    // infinite extension. Compare aligned points along the projected span.
    let projection = ((a.x - c.x) * vx + (a.y - c.y) * vy) / vv;
    let rate = dot / vv;
    let first = -projection / rate;
    let last = (1. - projection) / rate;
    let mut lo = first.min(last).max(0.);
    let mut hi = first.max(last).min(1.);
    let dz = d.z - c.z;
    let offset = Vec3::new(
        a.x - c.x - projection * vx,
        a.y - c.y - projection * vy,
        a.z - c.z - projection * dz,
    );
    let delta = Vec3::new(ux - rate * vx, uy - rate * vy, b.z - a.z - rate * dz);
    // Restrict the overlap to the same existing vertical history band.
    if delta.z.abs() <= f32::EPSILON {
        if offset.z.abs() >= REVISIT_Z {
            return false;
        }
    } else {
        let first = (-REVISIT_Z - offset.z) / delta.z;
        let last = (REVISIT_Z - offset.z) / delta.z;
        lo = lo.max(first.min(last));
        hi = hi.min(first.max(last));
    }
    let span = hi - lo;
    if !span.is_finite() || span <= f32::EPSILON {
        return false;
    }
    let norm = delta.x * delta.x + delta.y * delta.y + delta.z * delta.z;
    let closest = if norm > f32::EPSILON {
        (-(offset.x * delta.x + offset.y * delta.y + offset.z * delta.z) / norm).clamp(lo, hi)
    } else {
        lo
    };
    let x = offset.x + closest * delta.x;
    let y = offset.y + closest * delta.y;
    let z = offset.z + closest * delta.z;
    // Strict distance plus a positive-length vertical interval proves that
    // some finite projected span lies inside the old revisit corridor.
    x * x + y * y + z * z < REVISIT_RADIUS * REVISIT_RADIUS
}

#[derive(Clone, Default)]
pub(super) struct Trail {
    failed: VecDeque<[Vec3; 2]>,
    points: VecDeque<ObservedTrailPoint>,
    // Keep short final steps even when the loop detector coalesces them.
    last_leg: [Option<Vec3>; 2],
    separation_origins: Vec<Vec3>,
    used_crossings: Vec<CrossingReservation>,
    active_crossing: Option<Box<ActiveCrossing>>,
}

/// Advisory heading only. A repeated seam has no unique incoming occurrence.
pub(super) fn terminal_edge_heading(points: &[Vec3], seam: Vec3) -> Option<(f32, f32)> {
    let [prefix @ .., previous, last] = points else {
        return None;
    };
    if *last != seam || prefix.contains(&seam) || !previous.is_finite() || !last.is_finite() {
        return None;
    }
    let delta = (last.x - previous.x, last.y - previous.y);
    (delta.0.hypot(delta.1) > 0.).then_some(delta)
}

impl Trail {
    fn matches_revisit(prior: &ObservedTrailPoint, point: Vec3, arc: f32) -> bool {
        arc - prior.arc >= REVISIT_ARC
            && (prior.point.z - point.z).abs() < REVISIT_Z
            && prior.point.distance(point) < REVISIT_RADIUS
    }

    fn revisit_index(&self, point: Vec3, arc: f32) -> Option<usize> {
        self.points
            .iter()
            .rposition(|prior| Self::matches_revisit(prior, point, arc))
    }

    fn revisits(&self, point: Vec3, arc: f32) -> bool {
        self.revisit_index(point, arc).is_some()
    }

    /// Candidate is an already strict Clear executable horizon, never a raw
    /// tail. Prove a single old-region crossing and a checked exit in that
    /// same segment, with exact same-floor evidence and a distinct tangent.
    pub(super) fn certify_crossing(
        &self,
        plan: &wow_navigation::PlannedRoute,
    ) -> Option<CrossingProof> {
        if self.used_crossings.len() >= MAX_CROSSINGS || plan.integrity_issue().is_some() {
            return None;
        }
        let points = plan.points();
        let surfaces = plan
            .checked_segment_surfaces()?
            .iter()
            .copied()
            .collect::<Option<Vec<_>>>()?;
        self.certify_crossing_shape(
            points,
            surfaces,
            plan.rejection_identity()["identity"].as_u64()?,
        )
    }

    fn certify_crossing_shape(
        &self,
        points: &[Vec3],
        surfaces: Vec<RouteSurface>,
        plan_identity: u64,
    ) -> Option<CrossingProof> {
        if self.used_crossings.len() >= MAX_CROSSINGS || points.len() != surfaces.len() {
            return None;
        }
        let origin = *points.first()?;
        let latest = self.points.back()?;
        let start_arc = latest.arc + latest.point.distance(origin);
        let arcs = checked_strip_arcs(points);
        if !arcs
            .last()
            .is_some_and(|arc| arc.is_finite() && *arc > 0. && *arc <= 10.)
            || self.revisits(origin, start_arc)
            || checked_strip_self_returns(points, &arcs)
        {
            return None;
        }
        let mut prior_indices = std::collections::BTreeSet::new();
        let mut overlap = Vec::new();
        for (index, &point) in points.iter().enumerate().skip(1) {
            let mut hit = false;
            for (old, prior) in self.points.iter().enumerate() {
                if Self::matches_revisit(prior, point, start_arc + arcs[index]) {
                    let observed = prior.observation?;
                    if !observed.provenance.is_server()
                        || !observed.surface?.same_ground_identity(surfaces[index])
                    {
                        return None;
                    }
                    prior_indices.insert(old);
                    hit = true;
                }
            }
            if hit {
                overlap.push(index);
            }
        }
        let entry = *overlap.first()?;
        let last_overlap = *overlap.last()?;
        if overlap.len() != last_overlap - entry + 1 {
            return None;
        }
        let old_first = *prior_indices.first()?;
        let old_last = *prior_indices.last()?;
        if prior_indices.len() != old_last - old_first + 1 {
            return None;
        }
        let surface = surfaces[entry];
        // Stay on the exact same supported floor through entry and exit.
        let clear_margin = |index: usize| {
            self.points.iter().all(|prior| {
                start_arc + arcs[index] - prior.arc < REVISIT_ARC
                    || (prior.point.z - points[index].z).abs() >= REVISIT_Z
                    || prior.point.distance(points[index]) >= REVISIT_RADIUS + CROSSING_EXIT_MARGIN
            })
        };
        if !clear_margin(entry - 1) {
            return None;
        }
        let exit = (last_overlap + 1..points.len()).find(|&index| clear_margin(index))?;
        if !surfaces[entry - 1..=exit]
            .iter()
            .all(|s| s.same_ground_identity(surface))
        {
            return None;
        }
        let old_begin = old_first.saturating_sub(1);
        let old_end = (old_last + 1).min(self.points.len() - 1);
        let mut intersection = None;
        for index in entry - 1..exit {
            for prior in old_begin..old_end {
                let a = self.points.get(prior)?;
                let b = self.points.get(prior + 1)?;
                let (sa, sb) = (a.observation?, b.observation?);
                if !sa.provenance.is_server()
                    || !sb.provenance.is_server()
                    || !sa.surface?.same_ground_identity(surface)
                    || !sb.surface?.same_ground_identity(surface)
                {
                    return None;
                }
                if parallel_retrace_overlap(points[index], points[index + 1], a.point, b.point) {
                    return None;
                }
                if let Some(crossing) =
                    distinct_crossing(points[index], points[index + 1], a.point, b.point)
                    && intersection
                        .replace((crossing, [a.point, b.point]))
                        .is_some()
                {
                    return None;
                }
            }
        }
        let (intersection, prior_edge) = intersection?;
        if self.used_crossings.iter().any(|old| {
            old.surface.same_ground_identity(surface)
                && (old.intersection.distance(intersection) < REVISIT_RADIUS
                    || old.prior_edge == prior_edge
                    || old.prior_edge == [prior_edge[1], prior_edge[0]])
        }) {
            return None;
        }
        Some(CrossingProof {
            points: points.to_vec(),
            surfaces,
            plan_identity,
            entry,
            last_overlap,
            exit,
            prior_arcs: prior_indices.iter().map(|&i| self.points[i].arc).collect(),
            intersection,
            prior_edge,
            surface,
        })
    }

    /// Recheck the certificate against current history and the exact installed
    /// shape, then reserve once before installing. A failed/canceled reservation
    /// remains used, so a repeated episode cannot reopen it.
    pub(super) fn reserve_crossing(
        &mut self,
        plan: &wow_navigation::PlannedRoute,
        proof: CrossingProof,
        movement_id: u64,
        work_id: u64,
    ) -> bool {
        self.active_crossing = None;
        if self.certify_crossing(plan).as_ref() != Some(&proof) {
            return false;
        }
        let reservation = self.used_crossings.len();
        self.used_crossings.push(CrossingReservation {
            intersection: proof.intersection,
            prior_edge: proof.prior_edge,
            surface: proof.surface,
            completed: false,
        });
        self.active_crossing = Some(Box::new(ActiveCrossing {
            proof,
            movement_id,
            work_id,
            route_revision: None,
            index: 0,
            reservation,
        }));
        true
    }

    pub(super) fn bind_crossing_revision(&mut self, revision: u64) {
        if let Some(active) = self.active_crossing.as_mut() {
            active.route_revision = Some(revision);
        }
    }

    pub(super) fn revoke_crossing(&mut self) {
        self.active_crossing = None;
    }

    fn crossing_observation(
        &mut self,
        point: Vec3,
        arc: f32,
        observation: Option<GroundHistoryObservation>,
        repeated: bool,
    ) -> Option<ObservationOutcome> {
        let mut active = self.active_crossing.take()?;
        let observed = observation?;
        if !observed.crossing_eligible
            || active.route_revision != Some(observed.route_revision)
            || active.movement_id != observed.movement_id
            || active.work_id != observed.work_id
        {
            return None;
        }
        let proof = &active.proof;
        let mut index = active.index;
        if point != proof.points[index] {
            let previous = proof.points[index];
            index += 1;
            // The production cursor may skip a point it has already reached.
            // Do not skip a distinct unexecuted point or accept a projected pose.
            while proof.points.get(index).is_some_and(|&candidate| {
                candidate != point
                    && wow_navigation::checked_ground_waypoint_reached(previous, candidate)
            }) {
                index += 1;
            }
            if proof.points.get(index) != Some(&point) {
                return None;
            }
        }
        if !observed
            .surface
            .is_some_and(|s| s.same_ground_identity(proof.surfaces[index]))
        {
            return None;
        }
        if repeated
            && (index < proof.entry
                || index > proof.last_overlap
                || self.points.iter().any(|prior| {
                    Self::matches_revisit(prior, point, arc)
                        && !proof.prior_arcs.contains(&prior.arc)
                }))
        {
            return None;
        }
        active.index = index;
        // A verified new position outside the overlap consumes the exception.
        // Keep the used reservation even if later observations fail.
        if index >= proof.exit && observed.provenance.is_server() {
            let reservation = self.used_crossings.get_mut(active.reservation)?;
            if reservation.completed {
                return None;
            }
            reservation.completed = true;
            return Some(ObservationOutcome::CertifiedExit);
        }
        self.active_crossing = Some(active);
        repeated.then_some(ObservationOutcome::CertifiedCrossing)
    }

    pub(super) fn observe(&mut self, point: Vec3) -> bool {
        self.observe_with_evidence(point, None) == ObservationOutcome::Repeated
    }

    pub(super) fn observe_with_evidence(
        &mut self,
        point: Vec3,
        observation: Option<GroundHistoryObservation>,
    ) -> ObservationOutcome {
        if self.last_leg[1] != Some(point) {
            self.last_leg = [self.last_leg[1], Some(point)];
        }
        let mut arc = 0.;
        let mut append = true;
        if let Some(previous) = self.points.back() {
            let delta = point.distance(previous.point);
            if delta < 0.2 {
                arc = previous.arc;
                append = false;
            } else {
                arc = previous.arc + delta;
            }
        }
        let repeated = self.revisits(point, arc);
        let crossing = self.crossing_observation(point, arc, observation, repeated);
        if append {
            if self.points.len() == 256 {
                self.points.pop_front();
            }
            self.points.push_back(ObservedTrailPoint {
                point,
                arc,
                observation,
            });
        }
        crossing.unwrap_or(if repeated {
            ObservationOutcome::Repeated
        } else {
            ObservationOutcome::New
        })
    }

    #[cfg(test)]
    pub(super) fn completed_crossings(&self) -> usize {
        self.used_crossings.iter().filter(|r| r.completed).count()
    }

    /// A failed or dispatched recovery may not be repeated from the same
    /// operational neighborhood on a reissued copy of this objective.
    pub(super) fn can_reserve_separation(&self, origin: Vec3) -> bool {
        self.separation_origins.len() < 32
            && !self
                .separation_origins
                .iter()
                .any(|old| old.distance(origin) < 0.2)
    }

    pub(super) fn reserve_separation(&mut self, origin: Vec3) -> bool {
        if !self.can_reserve_separation(origin) {
            return false;
        }
        self.separation_origins.push(origin);
        true
    }

    pub(super) fn allows_replacement_step(&self, origin: Vec3, next: Vec3) -> bool {
        let [Some(previous), Some(current)] = self.last_leg else {
            return true;
        };
        // A move to a different contact invalidates this incoming heading.
        current != origin
            || !wow_navigation::route_reverses_heading(
                &[origin, next],
                (origin.x - previous.x, origin.y - previous.y),
            )
    }

    pub(super) fn recovery_departure(
        &self,
        origin: Vec3,
        next: Vec3,
    ) -> wow_navigation::RecoveryDeparture {
        if self.reverses_recent_departure(&[origin, next]) {
            wow_navigation::RecoveryDeparture::Retreat
        } else {
            wow_navigation::RecoveryDeparture::Preferred
        }
    }

    pub(super) fn allows_separation_step(&self, origin: Vec3, next: Vec3) -> bool {
        (next.x - origin.x).hypot(next.y - origin.y) >= 0.15
            && !self
                .separation_origins
                .iter()
                .any(|old| old.distance(origin) >= 0.2 && old.distance(next) < 0.2)
            && !self.returns_checked_horizon(&[origin, next])
    }

    // A failed approach is directional. Backing out or crossing a corridor
    // on another floor must remain possible. Compare checked steps, not
    // waypoint indices, work IDs or the semantic destination.
    pub(super) fn repeats_failure(&self, points: &[Vec3]) -> bool {
        self.failed.iter().any(|[a, b]| {
            points
                .windows(2)
                .any(|pair| same_approach(pair[0], pair[1], *a, *b))
        })
    }

    /// A checked horizon can be shorter than the ordinary 1.5-yard
    /// route-ranking window. Veto a meaningful returning leg even in such
    /// a short proof; the start point itself is not a new traversed leg.
    /// Future proof points are used only to veto a proposed next strip. They
    /// are not observations and cannot grant an actual crossing certificate.
    pub(super) fn projected_exact_suffix(
        &self,
        points: &[Vec3],
        actual: Vec3,
        seam: Vec3,
    ) -> Option<Self> {
        if points.last() != Some(&seam) {
            return None;
        }
        let mut matches = points
            .iter()
            .enumerate()
            .filter(|(_, point)| **point == actual);
        let (index, _) = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        let mut projected = self.clone();
        for &point in &points[index..] {
            projected.observe(point);
        }
        Some(projected)
    }

    /// Preference only, based on actual recent operational displacement.
    /// A new route revision or facing change is not evidence of motion.
    fn recent_departure_delta(&self, origin: Vec3) -> Option<(f32, f32)> {
        let latest = self.points.back()?;
        if latest.point.distance(origin) > REVISIT_RADIUS {
            return None;
        }
        let prior = self.points.iter().rev().find(|old| {
            let distance = origin.distance(old.point);
            distance >= 0.2 && (old.point.z - origin.z).abs() < REVISIT_Z
        })?;
        let dx = origin.x - prior.point.x;
        let dy = origin.y - prior.point.y;
        (dx.hypot(dy) > 0.).then_some((dx, dy))
    }

    pub(super) fn recent_departure_heading(&self, origin: Vec3) -> Option<f32> {
        let (dx, dy) = self.recent_departure_delta(origin)?;
        Some(dy.atan2(dx))
    }

    pub(super) fn reverses_recent_departure(&self, points: &[Vec3]) -> bool {
        let Some(&origin) = points.first() else {
            return false;
        };
        let Some(delta) = self.recent_departure_delta(origin) else {
            return false;
        };
        wow_navigation::route_reverses_heading(points, delta)
    }

    /// Recheck the outgoing strip against the settled incoming motion. The last
    /// exact leg matters even when loop history coalesced a short final step.
    pub(super) fn reverses_handoff(&self, points: &[Vec3]) -> bool {
        self.reverses_recent_departure(points)
            || points
                .first()
                .zip(points.get(1))
                .is_some_and(|(&from, &to)| !self.allows_replacement_step(from, to))
    }

    pub(super) fn returns_checked_horizon(&self, points: &[Vec3]) -> bool {
        if self.repeats_failure(points)
            || (points.len() >= 3
                && checked_strip_self_returns(points, &checked_strip_arcs(points)))
        {
            return true;
        }
        let Some((&first, rest)) = points.split_first() else {
            return false;
        };
        // A short escape must not immediately return to the obstruction.
        if let Some(next) = rest.first()
            && self
                .separation_origins
                .iter()
                .any(|old| old.distance(first) >= 0.6 && old.distance(*next) < 0.6)
        {
            return true;
        }
        let Some(&ObservedTrailPoint {
            point: previous,
            arc: total,
            ..
        }) = self.points.back()
        else {
            return false;
        };
        let mut arc = 0.;
        let mut prior = first;
        for &point in rest {
            arc += prior.distance(point);
            if arc > 0.001 && self.revisits(point, total + previous.distance(first) + arc) {
                return true;
            }
            prior = point;
        }
        false
    }

    fn first_return(&self, points: &[Vec3]) -> Option<(usize, usize, f32)> {
        let &ObservedTrailPoint {
            point: mut previous,
            arc: total,
            ..
        } = self.points.back()?;
        let mut arc = 0.;
        for (index, &point) in points.iter().enumerate() {
            arc += previous.distance(point);
            if arc > 16. {
                break;
            }
            if arc > 1.5
                && let Some(prior) = self.revisit_index(point, total + arc)
            {
                return Some((index, prior, arc));
            }
            previous = point;
        }
        None
    }

    pub(super) fn returns(&self, points: &[Vec3]) -> bool {
        self.repeats_failure(points) || self.first_return(points).is_some()
    }

    /// Exact match responsible for the unchanged history veto. Include
    /// actual adjacent observed points, not a separately inferred surface.
    pub(super) fn return_diagnostic(
        &self,
        plan: &wow_navigation::PlannedRoute,
    ) -> Option<serde_json::Value> {
        let (index, prior, arc) = self.first_return(plan.points())?;
        let latest = self.points.back()?;
        let matched = self.points.get(prior)?;
        let candidate = plan.points()[index];
        let mut next_distinct = None;
        let mut previous = candidate;
        let mut candidate_arc = arc;
        for (next_index, &point) in plan.points().iter().enumerate().skip(index + 1) {
            candidate_arc += previous.distance(point);
            if candidate_arc > 16. {
                break;
            }
            if !self.revisits(point, latest.arc + candidate_arc) {
                next_distinct = Some((next_index, point, candidate_arc));
                break;
            }
            previous = point;
        }
        Some(serde_json::json!({
            "candidate_index":index,"candidate_arc":arc,"candidate_point":candidate,
            "prior_index":prior,"prior_point":matched.diagnostic(),"distance":candidate.distance(matched.point),
            "vertical_distance":(candidate.z-matched.point.z).abs(),
            "current":latest.diagnostic(),"history_points":self.points.len(),
            "prior_context":self.points.iter().skip(prior.saturating_sub(3)).take(7).map(ObservedTrailPoint::diagnostic).collect::<Vec<_>>(),
            "candidate_prefix":plan.history_prefix_snapshot(latest.point,index),
            "first_distinct_after_match":next_distinct,
            "basis":"unchanged_same_objective_history_veto; surface evidence available only from matching accepted probe"
        }))
    }
}

#[derive(PartialEq)]
struct Objective {
    key: QuestWorkKey,
    destination: Vec3,
    scope: Scope,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Scope {
    map: u32,
    character: u64,
    stamp: ValidityStamp,
}

impl Scope {
    fn for_ground(map: u32, context: wow_navigation::GroundPreviewContext) -> Self {
        Self {
            map,
            character: context.character,
            stamp: ValidityStamp {
                state: Default::default(),
                movement: Default::default(),
                ..context.stamp
            },
        }
    }
}

fn same_approach(from: Vec3, to: Vec3, a: Vec3, b: Vec3) -> bool {
    let forward = (to.x - from.x) * (b.x - a.x) + (to.y - from.y) * (b.y - a.y);
    forward > 0. && parallel_retrace_overlap(from, to, a, b)
}

/// A completed attempt never grants movement authority. Match the current
/// physical observation and semantic goal, not a scan timestamp or route id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum VisionRepairMode {
    ExactOpening,
    StalledOpening,
    ShortObstruction,
    StructuralDeparture,
    SupplementalOpening,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum VisionRepairSource {
    Assets(wow_navigation::VisionAssetEvidence),
    #[cfg(test)]
    Synthetic,
}
impl VisionRepairSource {
    fn current(&self) -> bool {
        match self {
            Self::Assets(assets) => assets.current(),
            #[cfg(test)]
            Self::Synthetic => true,
        }
    }

    fn same_supported_origin(&self, next: &Self) -> bool {
        match (self, next) {
            (Self::Assets(old), Self::Assets(new)) => {
                old.origin_surface().is_some()
                    && old.origin_surface() == new.origin_surface()
                    && new.current()
                    && old.clone().include_current_survey(new)
            }
            #[cfg(test)]
            (Self::Synthetic, Self::Synthetic) => true,
            #[cfg(test)]
            _ => false,
        }
    }
}

/// Exact observed yaw fences worker results. The memo itself compares known
/// coverage on the existing ten-degree ray spacing, not yaw jitter or age.
#[derive(Clone, Debug)]
struct SupplementalBasis {
    actor_yaw: f32,
    known: Vec<(u8, f32, wow_navigation::detour::VisionDirectionalReason)>,
}

impl SupplementalBasis {
    fn new(actor_yaw: f32, frame: &wow_navigation::detour::LocalVisionFrame) -> Self {
        use wow_navigation::detour::VisionDirectionalReason::*;
        let known = frame
            .directional_evidence()
            .into_iter()
            .filter_map(|ray| {
                if ray.checked_depth_yards <= 0. && matches!(ray.reason, Unknown | Occluded) {
                    return None;
                }
                let sector = (ray.heading.to_degrees().rem_euclid(360.) / 10.).round() as u8 % 36;
                Some((sector, ray.checked_depth_yards, ray.reason))
            })
            .collect();
        Self { actor_yaw, known }
    }

    fn unchanged_or_weaker(&self, next: &Self) -> bool {
        next.known.iter().all(|(sector, depth, reason)| {
            self.known
                .iter()
                .any(|(before_sector, before_depth, before_reason)| {
                    before_sector == sector
                        && before_depth >= depth
                        && (before_reason == reason
                            || matches!(
                                reason,
                                wow_navigation::detour::VisionDirectionalReason::Unknown
                                    | wow_navigation::detour::VisionDirectionalReason::Occluded
                            ))
                })
        })
    }
}

#[derive(Clone, Debug)]
pub(super) struct VisionRepair {
    scope: Scope,
    origin: Vec3,
    blocked: Option<Vec3>,
    goal: Vec3,
    destination: WorldPosition,
    range: f32,
    survey_origin: Vec3,
    anchor: Option<f32>,
    support: wow_navigation::detour::VisionOriginSupport,
    source: VisionRepairSource,
    pub(super) mode: VisionRepairMode,
    pub(super) opening: Option<Vec3>,
    opening_depth: usize,
    supplemental_basis: Option<SupplementalBasis>,
    supplemental_assets: Option<wow_navigation::VisionAssetEvidence>,
}

impl VisionRepair {
    pub(super) fn new(
        context: wow_navigation::GroundPreviewContext,
        vision: super::local_vision::VisionContext,
        frame: &wow_navigation::detour::LocalVisionFrame,
        source: VisionRepairSource,
        blocked: Option<Vec3>,
        mode: VisionRepairMode,
        opening: Option<Vec3>,
    ) -> Self {
        Self {
            scope: Scope::for_ground(vision.origin.map, context),
            origin: vision.origin.point,
            blocked,
            goal: vision.goal,
            destination: vision.semantic_destination,
            range: vision.acceptable_range,
            survey_origin: frame.origin.point,
            anchor: frame.surface_anchor_z,
            support: frame.origin_support,
            source,
            mode,
            opening,
            opening_depth: opening.map_or(0, |point| frame.verified_opening_direction_depth(point)),
            supplemental_basis: (mode == VisionRepairMode::SupplementalOpening)
                .then(|| SupplementalBasis::new(vision.origin.orientation, frame)),
            supplemental_assets: None,
        }
    }

    pub(super) fn current(
        &self,
        context: wow_navigation::GroundPreviewContext,
        origin: WorldPosition,
        goal: Vec3,
        destination: WorldPosition,
        range: f32,
    ) -> bool {
        self.scope == Scope::for_ground(origin.map, context)
            && self.origin == origin.point
            && self.goal == goal
            && self.destination == destination
            && self.range == range
            && self.source.current()
            && self
                .supplemental_basis
                .as_ref()
                .is_none_or(|basis| origin.orientation == basis.actor_yaw)
            && self
                .supplemental_assets
                .as_ref()
                .is_none_or(wow_navigation::VisionAssetEvidence::current)
    }

    pub(super) fn record_supplemental_assets(
        &mut self,
        assets: wow_navigation::VisionAssetEvidence,
    ) {
        self.supplemental_assets = Some(assets);
    }

    fn same_site(&self, other: &Self) -> bool {
        self.scope == other.scope
            && self.origin == other.origin
            && self.goal == other.goal
            && self.destination == other.destination
            && self.range == other.range
            && self.survey_origin == other.survey_origin
            && self.anchor == other.anchor
            && self.support == other.support
            && self.mode == other.mode
            && (if self.mode == VisionRepairMode::SupplementalOpening {
                self.source.same_supported_origin(&other.source)
            } else {
                self.source == other.source
            })
            && match (&self.supplemental_basis, &other.supplemental_basis) {
                (Some(old), Some(new)) => old.unchanged_or_weaker(new),
                (None, None) => true,
                _ => false,
            }
            && self.supplemental_assets.as_ref().is_none_or(wow_navigation::VisionAssetEvidence::current)
            // A newly observed contiguous clear row can reopen this direction;
            // a reduced/unchanged survey cannot invalidate negative evidence.
            && other.opening_depth <= self.opening_depth
            && match (self.blocked, other.blocked) {
                (Some(a), Some(b)) => a == b || same_approach(self.origin, a, other.origin, b),
                (None, None) => true,
                _ => false,
            }
            && match (self.opening, other.opening) {
                (Some(a), Some(b)) => a == b || same_approach(self.origin, a, other.origin, b),
                (None, None) => true,
                _ => false,
            }
    }
}

#[derive(Clone, Debug)]
pub(super) struct VisionRepairAttempt {
    pub(super) key: VisionRepair,
    pub(super) completed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub(super) supplemental_frame:
        Option<std::sync::Arc<std::sync::OnceLock<wow_navigation::detour::LocalVisionFrame>>>,
    pub(super) sensor_lease: Option<std::sync::Arc<super::local_vision::VisionScanLease>>,
}
impl VisionRepairAttempt {
    pub(super) fn new(key: VisionRepair) -> Self {
        Self {
            supplemental_frame: (key.mode == VisionRepairMode::SupplementalOpening)
                .then(Default::default),
            key,
            completed: Default::default(),
            sensor_lease: None,
        }
    }
}

#[derive(Default)]
pub(super) struct History {
    vision_repairs: VecDeque<VisionRepair>,
    objectives: VecDeque<(Objective, Trail)>,
    failures: VecDeque<(Scope, [Vec3; 2])>,
    // Negative-only, actual static edge attempts survive objective reissues.
    departures: VecDeque<(Scope, wow_navigation::GroundDepartureWitness)>,
}

impl History {
    pub(super) fn repeated_repair(&self, key: &VisionRepair) -> bool {
        key.source.current() && self.vision_repairs.iter().any(|old| old.same_site(key))
    }

    pub(super) fn remember_repair(&mut self, key: VisionRepair) {
        if key.source.current() && !self.repeated_repair(&key) {
            self.vision_repairs.truncate(31);
            self.vision_repairs.push_front(key);
        }
    }

    pub(super) fn departure_attempts(
        &self,
        map: u32,
        context: wow_navigation::GroundPreviewContext,
    ) -> Vec<wow_navigation::GroundDepartureWitness> {
        let scope = Scope::for_ground(map, context);
        self.departures
            .iter()
            .filter(|(old, _)| *old == scope)
            .map(|(_, edge)| edge.clone())
            .collect()
    }

    pub(super) fn remember_departure(
        &mut self,
        context: wow_navigation::GroundPreviewContext,
        actual: WorldPosition,
        witness: wow_navigation::GroundDepartureWitness,
    ) -> bool {
        let scope = Scope::for_ground(actual.map, context);
        if witness.completion().is_none()
            || !witness.current(context, actual)
            || self
                .departures
                .iter()
                .any(|(old, edge)| *old == scope && edge.same_obstruction(&witness))
        {
            return false;
        }
        self.departures.truncate(31);
        self.departures.push_front((scope, witness));
        true
    }

    fn failed_edges(&self, scope: Scope) -> VecDeque<[Vec3; 2]> {
        self.failures
            .iter()
            .filter_map(|(k, e)| (*k == scope).then_some(*e))
            .collect()
    }

    pub(super) fn remember_failure(
        &mut self,
        movement: &PendingMovement,
        context: wow_navigation::GroundPreviewContext,
    ) {
        self.trail(movement, context);
        let (objective, trail) = &self.objectives[0];
        let scope = objective.scope;
        // Retain only the final approach, never a previous work item's
        // travel, a teleport or an unexecuted remainder of a route.
        let Some(end) = trail.points.back() else {
            return;
        };
        for (b, a) in trail
            .points
            .iter()
            .rev()
            .zip(trail.points.iter().rev().skip(1))
        {
            if end.arc - a.arc > REVISIT_ARC
                || b.point.distance(a.point) > REVISIT_RADIUS
                || b.observation
                    .is_none_or(|o| o.movement_id != movement.runtime.id.0)
            {
                break;
            }
            let edge = [a.point, b.point];
            if !self.failures.contains(&(scope, edge)) {
                self.failures.truncate(63);
                self.failures.push_front((scope, edge));
            }
        }
        let failed = self.failed_edges(scope);
        for (key, trail) in &mut self.objectives {
            if key.scope == scope {
                trail.failed.clone_from(&failed);
            }
        }
    }

    pub(super) fn trail(
        &mut self,
        movement: &PendingMovement,
        context: wow_navigation::GroundPreviewContext,
    ) -> &mut Trail {
        let objective = Objective {
            key: movement.work.key.clone(),
            destination: movement.requested_goal.point,
            scope: Scope::for_ground(movement.destination.map, context),
        };
        if let Some(i) = self.objectives.iter().position(|(k, _)| k == &objective) {
            if i != 0 {
                for (_, trail) in &mut self.objectives {
                    trail.revoke_crossing();
                }
                self.objectives.swap(0, i);
            }
        } else {
            for (_, trail) in &mut self.objectives {
                trail.revoke_crossing();
            }
            self.objectives.truncate(7);
            let failed = self.failed_edges(objective.scope);
            self.objectives.push_front((
                objective,
                Trail {
                    failed,
                    ..Default::default()
                },
            ));
        }
        let trail = &mut self.objectives[0].1;
        if trail.active_crossing.as_ref().is_some_and(|active| {
            active.movement_id != movement.runtime.id.0
                || active.work_id != movement.work.id.0
                || active.route_revision.is_some_and(|revision| {
                    movement
                        .installed_route_evidence
                        .is_none_or(|evidence| evidence.revision != revision)
                })
        }) {
            trail.revoke_crossing();
        }
        trail
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_uses_last_executed_leg_across_stops() {
        for (previous, current, next) in [
            (
                Vec3::new(-5597.655, -507.51172, 401.21722),
                Vec3::new(-5597.542, -507.6416, 401.24658),
                Vec3::new(-5598.2393, -507.633, 401.20322),
            ),
            (
                Vec3::new(-6156.72, 382.8129, 395.92636),
                Vec3::new(-6156.1387, 382.86722, 395.54242),
                Vec3::new(-6156.5776, 383.2864, 395.85507),
            ),
        ] {
            let mut trail = Trail::default();
            trail.observe(previous);
            assert!(trail.allows_replacement_step(current, next));
            trail.observe(current);
            trail.observe(current);
            assert!(!trail.allows_replacement_step(current, next));
            let forward = Vec3::new(current.x + 0.5, current.y, current.z);
            assert!(trail.allows_replacement_step(current, forward));
            assert!(trail.allows_replacement_step(forward, next));
        }
    }

    #[test]
    fn handoff_rejects_recorded_switchback_steps_without_rejecting_forward_exit() {
        let p = |x, y| Vec3::new(x, y, 0.);
        // Outgoing contacts in the switchback replay, sequences 161 and 172.
        for (prior, seam, next) in [
            (
                p(22.298294, -47.915733),
                p(21.897274, -47.793755),
                p(22.52685, -47.53194),
            ),
            (
                p(25.729412, -46.200127),
                p(25.770138, -46.18319),
                p(25.129105, -45.968815),
            ),
        ] {
            let mut trail = Trail::default();
            trail.observe(prior);
            trail.observe(seam);
            trail.observe(seam); // A status update does not erase the incoming leg.
            assert!(!trail.returns_checked_horizon(&[seam, next]));
            assert!(trail.reverses_handoff(&[seam, next]));
            let forward = p(2. * seam.x - prior.x, 2. * seam.y - prior.y);
            assert!(!trail.reverses_handoff(&[seam, forward]));
        }
    }

    #[test]
    fn failed_approach_tracks_direction_across_step_boundaries() {
        let p = |x, y| Vec3::new(x, y, 0.);
        let a = p(0., 0.);
        let b = p(0.7, 0.);
        let mut trail = Trail::default();
        trail.failed.push_back([a, b]);
        assert!(trail.returns_checked_horizon(&[a, b]));
        assert!(trail.returns_checked_horizon(&[a, p(0.35, 0.), b]));
        assert!(trail.returns_checked_horizon(&[p(-0.2, 0.), p(1., 0.)]));
        assert!(!trail.returns_checked_horizon(&[b, a]));
        assert!(!trail.returns_checked_horizon(&[b, p(1., 0.)]));
        assert!(!trail.returns_checked_horizon(&[a, a]));
        assert!(!trail.returns_checked_horizon(&[p(0., 1.), p(0.7, 1.)]));
    }

    #[test]
    fn failed_approach_does_not_block_transverse_crossings() {
        let p = |x, y| Vec3::new(x, y, 0.);
        let mut trail = Trail::default();
        trail.failed.push_back([p(0., 0.), p(0.7, 0.)]);
        for dx in [0., 0.001, -0.001] {
            assert!(!trail.returns_checked_horizon(&[p(0.35 - dx, -0.3), p(0.35 + dx, 0.3)]));
        }
    }

    #[test]
    fn terminal_heading_is_only_available_for_a_unique_installed_seam() {
        let a = Vec3::new(0., 0., 0.);
        let b = Vec3::new(1., 0., 0.);
        let seam = Vec3::new(1., 1., 0.);
        let heading = terminal_edge_heading(&[a, b, seam], seam).unwrap();
        assert!(wow_navigation::route_reverses_heading(&[seam, b], heading));
        assert!(!wow_navigation::route_reverses_heading(
            &[seam, Vec3::new(2., 1., 0.)],
            heading
        ));
        assert!(terminal_edge_heading(&[a, b], seam).is_none());
        assert!(terminal_edge_heading(&[seam, b, seam], seam).is_none());
        assert!(terminal_edge_heading(&[seam, seam], seam).is_none());
        assert!(terminal_edge_heading(&[seam], seam).is_none());
    }

    #[test]
    fn projected_exact_suffix_is_veto_only_and_rejects_wrong_or_ambiguous_seam() {
        let mut observed = Trail::default();
        let p = |x, y, z| Vec3::new(x, y, z);
        let actual = p(0., 0., 0.);
        let seam = p(2., 0., 0.);
        observed.observe(p(-1., 0., 0.));
        observed.observe(actual);
        let route = [actual, p(1., 0., 0.), seam];
        let projected = observed
            .projected_exact_suffix(&route, actual, seam)
            .unwrap();
        assert!(projected.reverses_recent_departure(&[seam, p(1.5, 0., 0.)]));
        assert!(!projected.reverses_recent_departure(&[seam, p(2., 0.5, 0.)]));
        assert_eq!(observed.points.back().unwrap().point, actual);
        assert_eq!(projected.points.back().unwrap().point, seam);
        assert!(
            observed
                .projected_exact_suffix(&route, p(0., 0., 1.), seam)
                .is_none()
        );
        assert!(
            observed
                .projected_exact_suffix(&route, actual, p(2., 0., 1.))
                .is_none()
        );
        assert!(
            observed
                .projected_exact_suffix(&[actual, actual, seam], actual, seam)
                .is_none()
        );
    }

    #[test]
    fn crossing_direction_requires_proper_perpendicular_intersection() {
        let p = |x, y, z| Vec3::new(x, y, z);
        assert_eq!(
            distinct_crossing(p(-1., 0., 0.), p(1., 0., 0.), p(0., -1., 0.), p(0., 1., 0.)),
            Some(p(0., 0., 0.))
        );
        assert!(
            distinct_crossing(p(-1., 0., 0.), p(1., 0., 0.), p(1., 0., 0.), p(-1., 0., 0.))
                .is_none(),
            "reverse"
        );
        assert!(parallel_retrace_overlap(
            p(-0.5, 0., 0.),
            p(0.5, 0., 0.),
            p(-1., 0., 0.),
            p(1., 0., 0.)
        ));
        assert!(parallel_retrace_overlap(
            p(0.5, 0.3, 0.),
            p(-0.5, 0.3, 0.),
            p(-1., 0., 0.),
            p(1., 0., 0.)
        ));
        assert!(
            !parallel_retrace_overlap(
                p(-0.5, 1.05, 0.),
                p(0.5, 1.05, 0.),
                p(-1., 0., 0.),
                p(1., 0., 0.)
            ),
            "separate corridor"
        );
        assert!(
            !parallel_retrace_overlap(
                p(-0.5, 0., 1.),
                p(0.5, 0., 1.),
                p(-1., 0., 0.),
                p(1., 0., 0.)
            ),
            "stacked"
        );
        assert!(
            !parallel_retrace_overlap(p(1.1, 0., 0.), p(2., 0., 0.), p(-1., 0., 0.), p(1., 0., 0.)),
            "disjoint finite span"
        );
        assert!(
            !parallel_retrace_overlap(p(0., -1., 0.), p(0., 1., 0.), p(-1., 0., 0.), p(1., 0., 0.)),
            "proper crossing"
        );

        assert!(
            distinct_crossing(
                p(-1., 0., 0.),
                p(1., 0., 0.),
                p(-1., 0.2, 0.),
                p(1., 0.2, 0.)
            )
            .is_none(),
            "parallel"
        );
        assert!(
            distinct_crossing(p(-1., 0., 0.), p(1., 0., 0.), p(0., -1., 1.), p(0., 1., 1.))
                .is_none(),
            "stacked"
        );
        assert!(
            distinct_crossing(p(-1., 0., 0.), p(1., 0., 0.), p(1., 0., 0.), p(1., 1., 0.))
                .is_none(),
            "touch only"
        );
    }

    #[test]
    #[ignore = "uses one real current Ground identity; synthetic coordinate-free crossing paths"]
    fn crossing_certificate_requires_exit_current_floor_and_unspent_exact_region() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let nav = wow_navigation::detour::NavigationData::new(root.join("mmaps")).unwrap();
        let ground = nav.route_surfaces(0, &[[-6_472.051, 352.52707, 378.63232]])[0].unwrap();
        let p = |x, y| Vec3::new(x, y, 0.);
        let mut trail = Trail::default();
        // Prior observed horizontal edge, then a distinct far continuation.
        // Arc values model earlier actual observations (no movement authority).
        for (i, (point, arc)) in [
            (p(-2., 0.), 0.),
            (p(-1., 0.), 1.),
            (p(-0.5, 0.), 1.5),
            (p(0.5, 0.), 2.5),
            (p(1., 0.), 3.),
            (p(2., 0.), 4.),
            (p(0., -2.), 12.),
        ]
        .into_iter()
        .enumerate()
        {
            trail.points.push_back(ObservedTrailPoint {
                point,
                arc,
                observation: Some(GroundHistoryObservation {
                    provenance: MovementProvenance::Server,
                    client_time: Some(i as u32),
                    revision: StateRevision(i as u64),
                    movement_id: 1,
                    work_id: 1,
                    route_revision: 1,
                    surface: Some(ground),
                    crossing_eligible: true,
                }),
            });
        }
        let points = [
            p(0., -2.),
            p(0., -1.2),
            p(0., -0.5),
            p(0., 0.5),
            p(0., 1.2),
            p(0., 2.),
        ];
        let proof = trail
            .certify_crossing_shape(&points, vec![ground; points.len()], 9)
            .expect("proper crossing and exit");
        // Merely counting one proper intersection is insufficient: the same
        // candidate can first retrace an old edge, then cross another one.
        for (side, offset) in [(-1., 0.), (1., 0.), (-1., -0.3)] {
            let mixed = [
                p(0., -2.),
                p(side, -1.2),
                p(side, offset),
                p(side * 0.6, offset),
                p(0., -0.5),
                p(0., 0.5),
                p(0., 1.2),
                p(0., 2.),
            ];
            assert!(
                trail
                    .certify_crossing_shape(&mixed, vec![ground; mixed.len()], 9)
                    .is_none(),
                "mixed parallel/reverse retrace followed by proper crossing: {side}, {offset}"
            );
        }
        let mut unknown = trail.clone();
        unknown.points[2].observation = None;
        assert!(
            unknown
                .certify_crossing_shape(&points, vec![ground; points.len()], 9)
                .is_none()
        );
        let mut other = ground;
        other.identity.polygon += 1;
        assert!(
            trail
                .certify_crossing_shape(&points, vec![other; points.len()], 9)
                .is_none()
        );
        assert!(
            trail
                .certify_crossing_shape(&points[..4], vec![ground; 4], 9)
                .is_none(),
            "no checked exit"
        );
        let looped = [
            p(0., -2.),
            p(0., -1.2),
            p(0., -0.5),
            p(0., 0.5),
            p(0., 1.2),
            p(0., 2.),
            p(0., 0.5),
            p(0., -0.5),
        ];
        assert!(
            trail
                .certify_crossing_shape(&looped, vec![ground; looped.len()], 9)
                .is_none(),
            "two revisit regions"
        );
        let mut reverse = trail.clone();
        reverse.points.back_mut().unwrap().point = p(2., 0.);
        let reverse_points = [
            p(2., 0.),
            p(1.2, 0.),
            p(0.5, 0.),
            p(-0.5, 0.),
            p(-1.2, 0.),
            p(-2., 0.),
        ];
        assert!(
            reverse
                .certify_crossing_shape(&reverse_points, vec![ground; reverse_points.len()], 9)
                .is_none()
        );
        // Same certified sequence consumes only on an observed new exit.
        // A stale revision/owner, unknown support, corrected or skipped
        // distinct point cannot consume or suppress an unrelated repeat.
        let activate = |mut history: Trail| {
            history.used_crossings.push(CrossingReservation {
                intersection: proof.intersection,
                prior_edge: proof.prior_edge,
                surface: proof.surface,
                completed: false,
            });
            history.active_crossing = Some(Box::new(ActiveCrossing {
                proof: proof.clone(),
                movement_id: 1,
                work_id: 1,
                route_revision: Some(2),
                index: 0,
                reservation: 0,
            }));
            history
        };
        let receipt = GroundHistoryObservation {
            provenance: MovementProvenance::Server,
            client_time: Some(100),
            revision: StateRevision(20),
            movement_id: 1,
            work_id: 1,
            route_revision: 2,
            surface: Some(ground),
            crossing_eligible: true,
        };
        let mut complete = activate(trail.clone());
        assert_eq!(
            complete.observe_with_evidence(points[1], Some(receipt)),
            ObservationOutcome::New
        );
        assert_eq!(
            complete.observe_with_evidence(points[2], Some(receipt)),
            ObservationOutcome::CertifiedCrossing
        );
        assert_eq!(
            complete.observe_with_evidence(points[3], Some(receipt)),
            ObservationOutcome::CertifiedCrossing
        );
        assert_eq!(
            complete.observe_with_evidence(points[4], Some(receipt)),
            ObservationOutcome::CertifiedExit
        );
        assert_eq!(complete.completed_crossings(), 1);
        for changed in [
            GroundHistoryObservation {
                route_revision: 3,
                ..receipt
            },
            GroundHistoryObservation {
                movement_id: 2,
                ..receipt
            },
            GroundHistoryObservation {
                work_id: 2,
                ..receipt
            },
            GroundHistoryObservation {
                surface: None,
                ..receipt
            },
            GroundHistoryObservation {
                crossing_eligible: false,
                ..receipt
            },
        ] {
            let mut stale = activate(trail.clone());
            stale.observe_with_evidence(points[1], Some(receipt));
            assert_eq!(
                stale.observe_with_evidence(points[2], Some(changed)),
                ObservationOutcome::Repeated
            );
            assert!(stale.active_crossing.is_none());
            assert_eq!(stale.completed_crossings(), 0);
        }
        let mut skipped = activate(trail.clone());
        skipped.observe_with_evidence(points[1], Some(receipt));
        assert_eq!(
            skipped.observe_with_evidence(points[3], Some(receipt)),
            ObservationOutcome::Repeated
        );
        assert!(skipped.active_crossing.is_none());
        // Reservation is persistent even when the active route is revoked.
        trail.used_crossings.push(CrossingReservation {
            intersection: proof.intersection,
            prior_edge: proof.prior_edge,
            surface: proof.surface,
            completed: false,
        });
        trail.active_crossing = Some(Box::new(ActiveCrossing {
            proof,
            movement_id: 1,
            work_id: 1,
            route_revision: Some(2),
            index: 0,
            reservation: 0,
        }));
        trail.revoke_crossing();
        assert!(
            trail
                .certify_crossing_shape(&points, vec![ground; points.len()], 9)
                .is_none(),
            "reserved once even on cancel"
        );
        assert_eq!(trail.completed_crossings(), 0);
    }

    #[test]
    fn history_diagnostic_preserves_same_instance_first_veto_and_other_floor() {
        let mut trail = Trail::default();
        let a = Vec3::new(0., 0., 0.);
        let b = Vec3::new(8., 0., 0.);
        trail.observe(a);
        trail.observe(b);
        assert_eq!(trail.first_return(&[b, a]), Some((1, 0, 8.)));
        assert!(
            !Trail::default().returns(&[b, a]),
            "independent instance has no prior path"
        );
        assert!(
            !trail.returns(&[b, Vec3::new(0., 0., 1.)]),
            "different floor is not a return under existing Z fence"
        );
    }

    #[test]
    fn separating_recovery_history_rejects_reissued_origin_and_reverse_microstep() {
        let mut trail = Trail::default();
        let a = Vec3::new(0., 0., 0.);
        let b = Vec3::new(0.7, 0., 0.);
        assert!(trail.reserve_separation(a));
        assert!(!trail.reserve_separation(a));
        assert!(!trail.reserve_separation(Vec3::new(0.1, 0., 0.)));
        assert!(trail.allows_separation_step(a, b));
        assert!(trail.reserve_separation(b));
        assert!(!trail.allows_separation_step(b, a));
        assert!(trail.returns_checked_horizon(&[b, Vec3::new(0.3, 0., 0.)]));
        assert!(!trail.returns_checked_horizon(&[b, Vec3::new(0.7, 0.7, 0.)]));
        assert!(!trail.allows_separation_step(b, Vec3::new(0.75, 0., 0.)));
        assert!(trail.allows_separation_step(b, Vec3::new(1.4, 0., 0.)));
    }

    #[test]
    fn exact_checked_strip_self_return_rejected_even_without_prior_trail() {
        // Captured indoor replay route install seq241, candidate
        // 6386790932067016336. The planned pair reaches within .823116yd
        // after 6.234725yd with .172302 Z difference. Existing thresholds.
        let points:Vec<Vec3>=serde_json::from_str(r#"[{"x":-6083.43603515625,"y":376.0416259765625,"z":393.90240478515625},{"x":-6083.916015625,"y":375.55615234375,"z":394.04669189453125},{"x":-6084.39892578125,"y":375.0733337402344,"z":394.1907958984375},{"x":-6084.8828125,"y":374.5916442871094,"z":394.33477783203125},{"x":-6085.3671875,"y":374.1102600097656,"z":394.47882080078125},{"x":-6084.94775390625,"y":373.5548095703125,"z":394.53802490234375},{"x":-6084.45556640625,"y":373.06085205078125,"z":394.57763671875},{"x":-6083.96240234375,"y":372.56781005859375,"z":394.6170349121094},{"x":-6083.47119140625,"y":372.0769958496094,"z":394.6012268066406},{"x":-6083.9033203125,"y":371.5793762207031,"z":394.70263671875},{"x":-6084.40576171875,"y":372.06390380859375,"z":394.734130859375},{"x":-6084.908203125,"y":372.5492248535156,"z":394.723876953125},{"x":-6085.41015625,"y":373.033935546875,"z":394.68707275390625},{"x":-6085.89990234375,"y":373.50689697265625,"z":394.651123046875},{"x":-6085.93603515625,"y":373.5416259765625,"z":394.64849853515625}]"#).unwrap();
        let arcs = checked_strip_arcs(&points);
        assert!(arcs[13] - arcs[4] >= REVISIT_ARC);
        assert!(points[4].distance(points[13]) < REVISIT_RADIUS);
        assert!(checked_strip_self_returns(&points, &arcs));
        let trail = Trail::default();
        assert!(trail.returns_checked_horizon(&points));
        assert_eq!(
            trail.points.len(),
            0,
            "projected rejection grants no observed history"
        );
        let short = [
            Vec3::new(0., 0., 0.),
            Vec3::new(1., 0., 0.),
            Vec3::new(1., 1., 0.),
            Vec3::new(0.1, 0., 0.),
        ];
        assert!(!trail.returns_checked_horizon(&short));
        let stacked = [
            Vec3::new(0., 0., 0.),
            Vec3::new(2., 0., 0.),
            Vec3::new(2., 2., 0.),
            Vec3::new(0., 2., 0.),
            Vec3::new(0.1, 0., 0.8),
        ];
        assert!(!trail.returns_checked_horizon(&stacked));
    }

    #[test]
    fn short_checked_horizon_cannot_reenter_previously_traversed_neighbor() {
        let mut trail = Trail::default();
        assert!(!trail.observe(Vec3::new(0., 0., 0.)));
        assert!(!trail.observe(Vec3::new(8., 0., 0.)));
        let current = Vec3::new(0.9, 0., 0.);
        assert!(!trail.observe(current));
        let short_return = [current, Vec3::new(0.7, 0., 0.)];
        assert!(
            !trail.returns(&short_return),
            "ordinary long-route threshold"
        );
        assert!(trail.returns_checked_horizon(&short_return));
        assert!(
            !trail.returns_checked_horizon(&[current, Vec3::new(0.9, 1., 0.)]),
            "a short distinct candidate is not rejected merely for shortness"
        );
    }
}
