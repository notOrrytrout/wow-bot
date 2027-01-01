//! Bounded, asset-backed approach guidance for a real directed floor change.
//! This does not authorize a step, change the semantic destination or infer
//! that an unknown surface is blocked.
use super::*;
use crate::{
    detour::{SurfaceIdentity, SurfaceKind},
    vmap::{GroundAgent, WmoArea, WmoPlacementIdentity},
};

pub const FLOOR_TRANSITION_CONTACT_RANGE: f32 = 0.6;

#[derive(Clone, Debug)]
pub struct FloorTransitionHint {
    context: GroundPreviewContext,
    pub contact: WorldPosition,
    pub original_goal: Vec3,
    pub original_range: f32,
    /// Concrete blocked original lookahead supports proactive guidance.
    /// An incomplete/unknown lookahead retains this as latent advisory only.
    pub proactive: bool,
    pub upper: SurfaceIdentity,
    pub lower: SurfaceIdentity,
    pub boundary: [Vec3; 2],
    sides: [Vec3; 2],
    surfaces: [RouteSurface; 2],
    upper_area: WmoArea,
    placement: WmoPlacementIdentity,
    lower_area: WmoArea,
    lower_placement: WmoPlacementIdentity,
    upper_agent: [u32; 4],
    lower_agent: [u32; 4],
    assets: VisionAssetEvidence,
}

impl FloorTransitionHint {
    pub fn matches(&self, context: GroundPreviewContext, map: u32, goal: Vec3, range: f32) -> bool {
        self.context.matches(context)
            && map == self.contact.map
            && self.original_goal == goal
            && self.original_range == range
            && self.assets.current()
    }
}

impl CheckedGroundHorizon {
    /// A reached transition contact is an ordinary checked seam, not
    /// semantic arrival. Prepare original-goal continuation at its endpoint.
    pub fn mark_floor_transition_contact_end(&mut self, hint: &FloorTransitionHint) {
        if self.segment.destination == hint.contact.point
            && self.endpoint.point.distance(hint.contact.point) <= FLOOR_TRANSITION_CONTACT_RANGE
        {
            self.segment.replan_at_end = true;
            self.continuation_hint = None;
            self.prepared = None;
        }
    }
}

pub struct FloorTransitionSelection {
    pub hint: FloorTransitionHint,
    pub plan: PlannedRoute,
    pub first: CheckedGroundHorizon,
    pub measured_via_cost: f32,
    pub approach_onward_contiguous: bool,
}

#[derive(Clone)]
struct Candidate {
    contact: WorldPosition,
    upper: SurfaceIdentity,
    lower: SurfaceIdentity,
    boundary: [Vec3; 2],
    sides: [Vec3; 2],
    surfaces: [RouteSurface; 2],
    area: WmoArea,
    placement: WmoPlacementIdentity,
    lower_area: WmoArea,
    lower_placement: WmoPlacementIdentity,
    upper_agent: [u32; 4],
    lower_agent: [u32; 4],
    assets: VisionAssetEvidence,
    upstream_delta: f32,
}

type ContactEvidence = (
    WorldPosition,
    WmoArea,
    WmoPlacementIdentity,
    VisionAssetEvidence,
    [u32; 4],
);
fn agent_identity(agent: GroundAgent) -> [u32; 4] {
    [
        agent.radius.to_bits(),
        agent.height.to_bits(),
        agent.slope_degrees.to_bits(),
        agent.climb.to_bits(),
    ]
}

fn directed_floor_portal_crossing(
    from: WorldPosition,
    to: WorldPosition,
    boundary: [Vec3; 2],
    sides: [Vec3; 2],
) -> bool {
    let side = |point| portal_side(boundary, point);
    let (upper, lower) = (side(sides[0]), side(sides[1]));
    upper * lower < 0.
        && side(from.point) * upper > 0.
        && side(to.point) * lower > 0.
        && crosses_exact_ground_portal(&[from, to], boundary)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TransitionPreflight {
    Blocked,
    Healthy,
    Unknown,
}

/// Optional planning may leave contact unknown on contention. An actual
/// crossing has only one dispatch/receipt pair. Re-read its own assets if
/// a planner holds the shared cache, without waiting or assuming support.
#[derive(Clone, Copy)]
enum TransitionQuery<'a> {
    Planning(&'a (dyn Fn() -> bool + Sync)),
    Execution(&'a Mutex<crate::vmap::FloorCache>),
}

impl MovementController {
    fn transition_contact(
        &self,
        map: u32,
        point: Vec3,
        orientation: f32,
        expected: SurfaceIdentity,
        stopped: &(dyn Fn() -> bool + Sync),
    ) -> Option<ContactEvidence> {
        self.transition_contact_with_surface(
            map,
            point,
            orientation,
            expected,
            None,
            TransitionQuery::Planning(stopped),
        )
    }

    fn transition_contact_with_surface(
        &self,
        map: u32,
        point: Vec3,
        orientation: f32,
        expected: SurfaceIdentity,
        route_surface: Option<RouteSurface>,
        query: TransitionQuery<'_>,
    ) -> Option<ContactEvidence> {
        let stopped: &(dyn Fn() -> bool + Sync) = match query {
            TransitionQuery::Planning(stopped) => stopped,
            TransitionQuery::Execution(_) => &|| false,
        };
        if stopped() {
            return None;
        }
        let nav = self.navigation.as_ref()?;
        let agent = nav.ground_agent(map, &[[point.x, point.y, point.z]])?;
        let mut assets = VisionAssetEvidence {
            origin_surface: None,
            assets: Default::default(),
        };
        let (sampled, used) = {
            let mut floors = match self.floors.try_lock() {
                Ok(floors) => floors,
                Err(std::sync::TryLockError::WouldBlock) => match query {
                    TransitionQuery::Planning(_) => return None,
                    TransitionQuery::Execution(private) => private.try_lock().ok()?,
                },
                Err(std::sync::TryLockError::Poisoned(_)) => return None,
            };
            floors.with_asset_evidence(|floors| {
                let z = floors.verified_support_height(&self.vmaps_dir, map, point, agent)?;
                if (z - point.z).abs() > crate::vmap::FLOOR_MATCH_YARDS {
                    return None;
                }
                Some((
                    z,
                    floors.area_floor(&self.vmaps_dir, map, Vec3::new(point.x, point.y, z))?,
                ))
            })
        };
        let (z, area) = sampled?;
        if !assets.collect(used) || !assets.collect(area.assets.clone()) {
            return None;
        }
        let (height, wmo) = area.contact?;
        let placement = area.placement?;
        if (height - z).abs() > crate::vmap::FLOOR_MATCH_YARDS || stopped() {
            return None;
        }
        let pose = WorldPosition {
            map,
            point: Vec3::new(point.x, point.y, z),
            orientation,
        };
        if let Some(surface) = route_surface {
            if surface.identity != expected
                || nav
                    .exact_own_ground_surface_current(surface, [point.x, point.y, z])
                    .is_none()
            {
                return None;
            }
        } else {
            let sample = nav.local_geometry_sample(map, &[[point.x, point.y, z]])?;
            let surface = sample.exact_surfaces.first().copied().flatten()?;
            if surface.kind != SurfaceKind::Ground
                || surface.identity != expected
                || !nav.exact_ground_support_current(
                    map,
                    &[[point.x, point.y, z]],
                    &[surface],
                    stopped,
                )
            {
                return None;
            }
        }
        let (_, mesh) = nav.surface_candidates_with_assets(
            map,
            &[SurfaceProbe {
                point: [point.x, point.y, z],
                raw_terrain_height: None,
                route_height: None,
                previous: None,
            }],
        );
        if !mesh.is_some_and(|used| assets.collect(used)) || !assets.current() {
            return None;
        }
        Some((pose, wmo, placement, assets, agent_identity(agent)))
    }

    pub fn reached_floor_transition_contact(
        &self,
        hint: &FloorTransitionHint,
        actual: WorldPosition,
    ) -> bool {
        self.transition_contact_matches(hint, actual, TransitionQuery::Execution(&Mutex::default()))
    }

    fn transition_contact_matches(
        &self,
        hint: &FloorTransitionHint,
        actual: WorldPosition,
        query: TransitionQuery<'_>,
    ) -> bool {
        if actual.map != hint.contact.map
            || actual.point.distance(hint.contact.point) > FLOOR_TRANSITION_CONTACT_RANGE
        {
            return false;
        }
        self.transition_contact_with_surface(
            actual.map,
            actual.point,
            actual.orientation,
            hint.upper,
            Some(hint.surfaces[0]),
            query,
        )
        .is_some_and(|(pose, area, placement, _, agent)| {
            pose.point.distance(actual.point) <= crate::vmap::FLOOR_MATCH_YARDS
                && area == hint.upper_area
                && placement == hint.placement
                && agent == hint.upper_agent
        })
    }

    /// Before dispatch, the ordinary checked installed cursor itself must
    /// own the adjacent upper/lower support pair for this actual leg.
    /// The stored transition hint alone is not execution/crossing evidence.
    pub fn checked_floor_transition_dispatch(
        &self,
        hint: &FloorTransitionHint,
        from: WorldPosition,
        to: WorldPosition,
    ) -> bool {
        let owned = {
            let route = lock_recover(&self.route);
            route.as_ref().is_some_and(|route| {
                route.map == from.map
                    && route.connector_end_policy == ConnectorEndPolicy::CheckedEndpoint
                    && route.connector_prefix_len == route.points.len()
                    && route
                        .index
                        .checked_sub(1)
                        .and_then(|i| route.surfaces.get(i))
                        .copied()
                        .flatten()
                        .zip(route.surfaces.get(route.index).copied().flatten())
                        .is_some_and(|(upper, lower)| {
                            upper.same_ground_identity(hint.surfaces[0])
                                && lower.same_ground_identity(hint.surfaces[1])
                        })
            })
        };
        owned
            && self.strictly_clear_ground_step(from, to.point)
            && self.confirms_floor_transition_crossing(hint, from, to)
    }

    pub fn confirms_floor_transition_crossing(
        &self,
        hint: &FloorTransitionHint,
        from: WorldPosition,
        to: WorldPosition,
    ) -> bool {
        self.transition_crossing_matches(
            hint,
            from,
            to,
            TransitionQuery::Execution(&Mutex::default()),
        )
    }

    fn transition_crossing_matches(
        &self,
        hint: &FloorTransitionHint,
        from: WorldPosition,
        to: WorldPosition,
        query: TransitionQuery<'_>,
    ) -> bool {
        if from.map != to.map
            || from.map != hint.contact.map
            || !directed_floor_portal_crossing(from, to, hint.boundary, hint.sides)
            || !hint.assets.current()
        {
            return false;
        }
        let Some((_, a, placement, _, agent)) = self.transition_contact_with_surface(
            from.map,
            from.point,
            from.orientation,
            hint.upper,
            None,
            query,
        ) else {
            return false;
        };
        let Some((_, b, lower_placement, _, lower_agent)) = self.transition_contact_with_surface(
            to.map,
            to.point,
            to.orientation,
            hint.lower,
            None,
            query,
        ) else {
            return false;
        };
        a == hint.upper_area
            && placement == hint.placement
            && agent == hint.upper_agent
            && b == hint.lower_area
            && lower_placement == hint.lower_placement
            && lower_agent == hint.lower_agent
    }

    fn capture_transition_leg(
        &self,
        from: WorldPosition,
        to: Vec3,
        assets: &mut VisionAssetEvidence,
    ) -> bool {
        let Some(nav) = self.navigation.as_ref() else {
            return false;
        };
        let probe = self.isolated_probe(from.point.distance(to));
        probe
            .validate_local_geometry_capture(
                nav,
                from,
                MovementStep {
                    next: to,
                    ground_heights: None,
                    remaining: from.point.distance(to),
                    remaining_basis: RouteDistanceBasis::ThreeD,
                    remaining_target: to,
                },
                Some(assets),
            )
            .is_ok()
            && probe.strictly_clear_ground_step(from, to)
    }

    /// Determine whether the retained ordinary hint has a concrete local
    /// geometry obstruction within the existing four-strip lookahead.
    /// Unavailable proofs, cancelled work or ambiguous support are not
    /// evidence to displace an incumbent ordinary route.
    fn transition_ordinary_preflight(
        &self,
        raw: &PlannedRoute,
        request: GroundStaticJoinRequest,
        stopped: &(dyn Fn() -> bool + Sync),
        allowed: &impl Fn(WorldPosition, Vec3) -> bool,
    ) -> TransitionPreflight {
        let mut hint = raw.clone();
        let mut current = request.current;
        for _ in 0..4 {
            let mut diagnostic = GroundHorizonDiagnostic::default();
            let proof = self.checked_ground_horizon_observed(
                &hint,
                GroundStaticJoinRequest { current, ..request },
                stopped,
                allowed,
                &mut diagnostic,
            );
            if stopped() {
                return TransitionPreflight::Unknown;
            }
            if diagnostic.step_geometry.as_ref().is_some_and(|geometry| {
                geometry["static_clearance"] == "blocked"
                    || (geometry["assessment"] == "blocked"
                        && geometry["samples"].as_array().is_some_and(|samples| {
                            !samples.is_empty()
                                && samples.iter().all(|sample| sample["available"] == true)
                                && samples.iter().any(|sample| sample["height"].is_null())
                        }))
            }) {
                return TransitionPreflight::Blocked;
            }
            let Some(proof) = proof else {
                return TransitionPreflight::Unknown;
            };
            let Some(next) = proof.continuation_hint else {
                return if proof.endpoint.point.distance(request.destination)
                    <= request.acceptable_range
                {
                    TransitionPreflight::Healthy
                } else {
                    TransitionPreflight::Unknown
                };
            };
            current = proof.endpoint;
            hint = next;
        }
        TransitionPreflight::Healthy
    }

    /// Use the existing immutable directed route graph and exact WMO contact
    /// evidence to find an upstream approach target. The caller provides
    /// the original selected candidate and all current route/step risk gates.
    /// The returned initial strip remains advisory until normal lane admission.
    pub fn plan_floor_transition(
        &self,
        raw: &PlannedRoute,
        request: GroundStaticJoinRequest,
        stopped: &(dyn Fn() -> bool + Sync),
        allow_route: impl Fn(WorldPosition, &PlannedRoute) -> bool,
        allow_step: impl Fn(WorldPosition, Vec3) -> bool,
        eligibility: (impl Fn(f32, f32) -> bool, impl Fn(&[Vec3]) -> bool),
    ) -> Option<FloorTransitionSelection> {
        self.plan_floor_transition_inner(
            raw,
            request,
            stopped,
            allow_route,
            allow_step,
            (eligibility, false),
        )
    }

    /// Late search recovery must also prove the crossing from the projected
    /// arrival pose and an independent checked leg on the far side.
    pub fn plan_late_floor_transition(
        &self,
        raw: &PlannedRoute,
        request: GroundStaticJoinRequest,
        stopped: &(dyn Fn() -> bool + Sync),
        allow_route: impl Fn(WorldPosition, &PlannedRoute) -> bool,
        allow_step: impl Fn(WorldPosition, Vec3) -> bool,
        eligibility: (impl Fn(f32, f32) -> bool, impl Fn(&[Vec3]) -> bool),
    ) -> Option<FloorTransitionSelection> {
        self.plan_floor_transition_inner(
            raw,
            request,
            stopped,
            allow_route,
            allow_step,
            (eligibility, true),
        )
    }

    fn plan_floor_transition_inner(
        &self,
        raw: &PlannedRoute,
        request: GroundStaticJoinRequest,
        stopped: &(dyn Fn() -> bool + Sync),
        allow_route: impl Fn(WorldPosition, &PlannedRoute) -> bool,
        allow_step: impl Fn(WorldPosition, Vec3) -> bool,
        eligibility: ((impl Fn(f32, f32) -> bool, impl Fn(&[Vec3]) -> bool), bool),
    ) -> Option<FloorTransitionSelection> {
        let ((allow_cost, allow_projected_path), late) = eligibility;
        if stopped()
            || raw.integrity_issue().is_some()
            || raw.destination != request.destination
            || raw.map != request.current.map
            || !allow_route(request.current, raw)
        {
            return None;
        }
        let preflight = self.transition_ordinary_preflight(raw, request, stopped, &allow_step);
        if preflight == TransitionPreflight::Healthy || stopped() {
            return None;
        }
        let nav = self.navigation.as_ref()?;
        let goal_surface = raw.surfaces.last().copied().flatten()?;
        let (physical_goal, _, goal_placement, goal_assets, _) = self.transition_contact(
            request.current.map,
            request.destination,
            request.current.orientation,
            goal_surface.identity,
            stopped,
        )?;
        let original_cost = raw
            .measurements(request.current)?
            .planned_polyline
            .three_d_yards;
        let mut pairs = Vec::new();
        let mut indices = Vec::new();
        for (index, window) in raw.surfaces.windows(2).enumerate() {
            let (Some(a), Some(b)) = (window[0], window[1]) else {
                continue;
            };
            if stopped() {
                return None;
            }
            if a.kind == SurfaceKind::Ground
                && b.kind == SurfaceKind::Ground
                && a.identity != b.identity
                && pairs.last().is_none_or(|previous: &[RouteSurface; 2]| {
                    previous[0].identity != a.identity || previous[1].identity != b.identity
                })
            {
                pairs.push([a, b]);
                indices.push(index);
            }
        }
        let mut candidates = Vec::new();
        for (pair_index, portal) in
            nav.cached_corridor_portals(request.current.map, &pairs, stopped)
        {
            if stopped() {
                return None;
            }
            let index = indices[pair_index];
            let [upper_id, lower_id] = portal.surfaces;
            let map = request.current.map;
            let orientation = request.current.orientation;
            let Some((upper, _, _, upper_assets, upper_agent)) =
                self.transition_contact(map, portal.sides[0].point, orientation, upper_id, stopped)
            else {
                continue;
            };
            let Some((lower, lower_area, lower_placement, lower_assets, lower_agent)) =
                self.transition_contact(map, portal.sides[1].point, orientation, lower_id, stopped)
            else {
                continue;
            };
            let drop = upper.point.z - lower.point.z;
            // Both directions use actual physical rise/fall toward the goal,
            // not the start's absolute outdoor elevation.
            if drop.abs() <= 0.01
                || (lower.point.z - request.destination.z).abs()
                    >= (upper.point.z - request.destination.z).abs()
            {
                continue;
            }
            let Some((upstream, area, placement, upstream_assets, _)) = (0..=index)
                .rev()
                .take_while(|&ordinal| {
                    raw.surfaces[ordinal].is_some_and(|surface| surface.identity == upper_id)
                })
                .filter_map(|ordinal| {
                    self.transition_contact(
                        map,
                        raw.points[ordinal],
                        orientation,
                        upper_id,
                        stopped,
                    )
                })
                .last()
            else {
                continue;
            };
            if placement != goal_placement
                || (upstream.point.z - physical_goal.point.z).abs()
                    <= crate::vmap::FLOOR_MATCH_YARDS
            {
                continue;
            }
            let [p, q] = portal.boundary;
            let (tx, ty) = (q.x - p.x, q.y - p.y);
            let (nx, ny) = (
                upper.point.x - (p.x + q.x) * 0.5,
                upper.point.y - (p.y + q.y) * 0.5,
            );
            let normal = nx.hypot(ny);
            if normal <= 0.1 {
                continue;
            }
            for fraction in [0.15_f32, 0.35, 0.5, 0.65, 0.85] {
                for inset in [0.4_f32, 0.8, 1.6, 2.4] {
                    if stopped() {
                        return None;
                    }
                    let point = Vec3::new(
                        p.x + tx * fraction + nx / normal * inset,
                        p.y + ty * fraction + ny / normal * inset,
                        portal.sides[0].point.z,
                    );
                    let Some((
                        contact,
                        contact_area,
                        contact_placement,
                        contact_assets,
                        contact_agent,
                    )) = self.transition_contact(map, point, orientation, upper_id, stopped)
                    else {
                        continue;
                    };
                    if contact_area != area
                        || contact_placement != placement
                        || contact_agent != upper_agent
                        || (contact.point.z - upper.point.z) * drop < 0.
                    {
                        continue;
                    }
                    let mut assets = VisionAssetEvidence {
                        origin_surface: None,
                        assets: Default::default(),
                    };
                    if !assets.collect(portal.assets.clone())
                        || !assets.collect(upper_assets.assets.clone())
                        || !assets.collect(lower_assets.assets.clone())
                        || !assets.collect(upstream_assets.assets.clone())
                        || !assets.collect(contact_assets.assets.clone())
                        || !assets.collect(goal_assets.assets.clone())
                        || !assets.current()
                    {
                        continue;
                    }
                    candidates.push(Candidate {
                        contact,
                        upper: upper_id,
                        lower: lower_id,
                        boundary: portal.boundary,
                        sides: [upper.point, lower.point],
                        surfaces: pairs[pair_index],
                        area,
                        placement: placement.clone(),
                        lower_area,
                        lower_placement: lower_placement.clone(),
                        upper_agent,
                        lower_agent,
                        assets,
                        upstream_delta: (contact.point.z - upstream.point.z).abs(),
                    });
                }
            }
        }
        candidates.sort_by(|a, b| {
            a.upstream_delta.total_cmp(&b.upstream_delta).then_with(|| {
                a.contact
                    .point
                    .distance(request.current.point)
                    .total_cmp(&b.contact.point.distance(request.current.point))
            })
        });
        for mut candidate in candidates.into_iter().take(24) {
            if stopped() {
                return None;
            }
            let Ok(onward) =
                self.plan_route_cancellable(candidate.contact, request.destination, stopped)
            else {
                continue;
            };
            if !allow_route(candidate.contact, &onward) || onward.integrity_issue().is_some() {
                continue;
            }
            let mut pending_proof = self.checked_ground_horizon(
                &onward,
                GroundStaticJoinRequest {
                    current: candidate.contact,
                    ..request
                },
                stopped,
                &allow_step,
            );
            let mut origin = candidate.contact;
            let mut path = vec![origin];
            let mut arc = 0.;
            let mut crossed = false;
            // Exact finite crossing may require more than one ten-yard
            // strip. Fresh ordinary replan only at a proved endpoint.
            for _ in 0..4 {
                let Some(proof) = pending_proof.take() else {
                    break;
                };
                if stopped() {
                    return None;
                }
                if !allow_route(origin, &proof.segment) {
                    break;
                }
                let mut valid = true;
                for &point in proof.segment.points().iter().skip(1) {
                    let previous = path.last().unwrap().point;
                    let step = previous.distance(point);
                    if step <= 0. || step > 0.71 {
                        valid = false;
                        break;
                    }
                    if path.len() >= 2 {
                        let before = path[path.len() - 2].point;
                        let (dx, dy) = (previous.x - before.x, previous.y - before.y);
                        let (ex, ey) = (point.x - previous.x, point.y - previous.y);
                        if dx * ex + dy * ey < -0.65 * dx.hypot(dy) * ex.hypot(ey) {
                            valid = false;
                            break;
                        }
                    }
                    let mut projected: Vec<_> = path.iter().map(|pose| pose.point).collect();
                    projected.push(point);
                    if !allow_projected_path(&projected)
                        || !self.capture_transition_leg(
                            *path.last().unwrap(),
                            point,
                            &mut candidate.assets,
                        )
                    {
                        valid = false;
                        break;
                    }
                    arc += step;
                    path.push(WorldPosition {
                        point,
                        ..proof.endpoint
                    });
                }
                if !valid {
                    break;
                }
                origin = proof.endpoint;
                if let Some(surfaces) = proof.segment.checked_segment_surfaces()
                    && proof
                        .segment
                        .points()
                        .windows(2)
                        .zip(surfaces.windows(2))
                        .any(|(pair, surfaces)| {
                            let (Some(a), Some(b)) = (surfaces[0], surfaces[1]) else {
                                return false;
                            };
                            if a.identity != candidate.upper || b.identity != candidate.lower {
                                return false;
                            }
                            let from = WorldPosition {
                                point: pair[0],
                                ..proof.endpoint
                            };
                            let to = WorldPosition {
                                point: pair[1],
                                ..proof.endpoint
                            };
                            if !directed_floor_portal_crossing(
                                from,
                                to,
                                candidate.boundary,
                                candidate.sides,
                            ) {
                                return false;
                            }
                            let Some((_, area, placement, upper_assets, agent)) = self
                                .transition_contact_with_surface(
                                    from.map,
                                    from.point,
                                    from.orientation,
                                    candidate.upper,
                                    Some(a),
                                    TransitionQuery::Planning(stopped),
                                )
                            else {
                                return false;
                            };
                            let Some((_, lower_area, lower_placement, lower_assets, lower_agent)) =
                                self.transition_contact_with_surface(
                                    to.map,
                                    to.point,
                                    to.orientation,
                                    candidate.lower,
                                    Some(b),
                                    TransitionQuery::Planning(stopped),
                                )
                            else {
                                return false;
                            };
                            area == candidate.area
                                && placement == candidate.placement
                                && agent == candidate.upper_agent
                                && lower_area == candidate.lower_area
                                && lower_placement == candidate.lower_placement
                                && lower_agent == candidate.lower_agent
                                && (to.point.z - physical_goal.point.z).abs()
                                    < (candidate.contact.point.z - physical_goal.point.z).abs()
                                && candidate.assets.collect(upper_assets.assets)
                                && candidate.assets.collect(lower_assets.assets)
                        })
                {
                    crossed = true;
                    break;
                }
                let next_request = GroundStaticJoinRequest {
                    current: origin,
                    ..request
                };
                pending_proof = proof.continuation_hint.as_ref().and_then(|tail| {
                    self.checked_ground_horizon(tail, next_request, stopped, &allow_step)
                });
                if pending_proof.is_none() && !stopped() {
                    pending_proof = self
                        .plan_route_cancellable(origin, request.destination, stopped)
                        .ok()
                        .filter(|fresh| {
                            fresh.integrity_issue().is_none() && allow_route(origin, fresh)
                        })
                        .and_then(|fresh| {
                            self.checked_ground_horizon(&fresh, next_request, stopped, &allow_step)
                        });
                }
            }
            if !crossed || !arc.is_finite() || stopped() {
                tracing::trace!(contact=?candidate.contact,upstream_delta=candidate.upstream_delta,arc,crossed,"floor transition candidate crossing not proved");
                continue;
            }
            let Ok(approach) =
                self.plan_route_cancellable(request.current, candidate.contact.point, stopped)
            else {
                continue;
            };
            if !allow_route(request.current, &approach) || approach.integrity_issue().is_some() {
                continue;
            }
            let Some(mut first) = self.checked_ground_horizon(
                &approach,
                GroundStaticJoinRequest {
                    destination: candidate.contact.point,
                    acceptable_range: FLOOR_TRANSITION_CONTACT_RANGE,
                    use_3d_arrival: true,
                    ..request
                },
                stopped,
                &allow_step,
            ) else {
                continue;
            };
            let Ok(via) = self.plan_ground_route_via(
                request.current,
                candidate.contact.point,
                request.destination,
                stopped,
            ) else {
                continue;
            };
            if via.integrity_issue().is_some() || !allow_route(request.current, &via) {
                continue;
            }
            let full_cost = via
                .measurements(request.current)?
                .planned_polyline
                .three_d_yards;
            if !full_cost.is_finite() || !allow_cost(original_cost, full_cost) || stopped() {
                continue;
            }
            let checked_points = first.segment.points();
            if !allow_projected_path(checked_points)
                || checked_points.windows(2).any(|pair| {
                    !self.capture_transition_leg(
                        WorldPosition {
                            point: pair[0],
                            ..request.current
                        },
                        pair[1],
                        &mut candidate.assets,
                    )
                })
            {
                continue;
            }
            // Only concatenate actual checked vectors at a shared exact seam.
            // Otherwise approach and onward are independent bounded projections;
            // the unproved gap is not part of this advisory certificate.
            let approach_onward_contiguous =
                checked_points.last() == Some(&candidate.contact.point);
            if approach_onward_contiguous {
                let combined: Vec<_> = checked_points
                    .iter()
                    .copied()
                    .chain(path.iter().skip(1).map(|pose| pose.point))
                    .collect();
                if !allow_projected_path(&combined) {
                    continue;
                }
            }
            // Keep the immutable baseline operation budget. The measured
            // complete via cost is only a bounded eligibility check.
            first.full_hint_cost = original_cost;
            let hint = FloorTransitionHint {
                context: request.context,
                contact: candidate.contact,
                original_goal: request.destination,
                original_range: request.acceptable_range,
                proactive: preflight == TransitionPreflight::Blocked,
                upper: candidate.upper,
                lower: candidate.lower,
                boundary: candidate.boundary,
                sides: candidate.sides,
                surfaces: candidate.surfaces,
                upper_area: candidate.area,
                placement: candidate.placement,
                lower_area: candidate.lower_area,
                lower_placement: candidate.lower_placement,
                upper_agent: candidate.upper_agent,
                lower_agent: candidate.lower_agent,
                assets: candidate.assets,
            };
            if late && hint.proactive {
                let mut proof_assets = hint.assets.clone();
                let mut approach_path = vec![request.current.point];
                let mut approach_leg = first.clone();
                let mut reached = None;
                let contact_request = GroundStaticJoinRequest {
                    destination: hint.contact.point,
                    acceptable_range: FLOOR_TRANSITION_CONTACT_RANGE,
                    use_3d_arrival: true,
                    ..request
                };
                for _ in 0..4 {
                    if stopped()
                        || !approach_leg.captured_assets_current()
                        || approach_leg.segment.points().first() != approach_path.last()
                    {
                        break;
                    }
                    approach_path.extend(approach_leg.segment.points().iter().skip(1).copied());
                    if !allow_projected_path(&approach_path) {
                        break;
                    }
                    if self.transition_contact_matches(
                        &hint,
                        approach_leg.endpoint,
                        TransitionQuery::Planning(stopped),
                    ) {
                        reached = Some(approach_leg.endpoint);
                        break;
                    }
                    let Some(tail) = approach_leg.continuation_hint.as_ref() else {
                        break;
                    };
                    let Some(next) = self.checked_ground_horizon(
                        tail,
                        GroundStaticJoinRequest {
                            current: approach_leg.endpoint,
                            ..contact_request
                        },
                        stopped,
                        &allow_step,
                    ) else {
                        break;
                    };
                    approach_leg = next;
                }
                let Some(reached) = reached else {
                    continue;
                };
                if !approach_path.windows(2).all(|pair| {
                    self.capture_transition_leg(
                        WorldPosition {
                            point: pair[0],
                            ..request.current
                        },
                        pair[1],
                        &mut proof_assets,
                    )
                }) {
                    continue;
                }
                let Some((_, area, placement, assets, agent)) = self
                    .transition_contact_with_surface(
                        reached.map,
                        reached.point,
                        reached.orientation,
                        hint.upper,
                        Some(hint.surfaces[0]),
                        TransitionQuery::Planning(stopped),
                    )
                else {
                    continue;
                };
                if area != hint.upper_area
                    || placement != hint.placement
                    || agent != hint.upper_agent
                    || !proof_assets.collect(assets.assets)
                    || !proof_assets.current()
                {
                    continue;
                }
                let Ok(onward) = self.plan_route_cancellable(reached, request.destination, stopped)
                else {
                    continue;
                };
                if !allow_route(reached, &onward) || onward.integrity_issue().is_some() {
                    continue;
                }
                let mut pending = self.checked_ground_horizon(
                    &onward,
                    GroundStaticJoinRequest {
                        current: reached,
                        ..request
                    },
                    stopped,
                    &allow_step,
                );
                let mut projected = approach_path;
                let mut crossed = false;
                let mut independent = false;
                let mut endpoint = reached;
                for _ in 0..4 {
                    let Some(leg) = pending.take() else {
                        break;
                    };
                    if stopped()
                        || !leg.captured_assets_current()
                        || !allow_route(endpoint, &leg.segment)
                        || leg.segment.points().first() != projected.last()
                        || !leg.segment.points().windows(2).all(|pair| {
                            self.capture_transition_leg(
                                WorldPosition {
                                    point: pair[0],
                                    ..endpoint
                                },
                                pair[1],
                                &mut proof_assets,
                            )
                        })
                    {
                        break;
                    }
                    let before_crossed = crossed;
                    for pair in leg.segment.points().windows(2) {
                        let from = WorldPosition {
                            point: pair[0],
                            ..endpoint
                        };
                        let to = WorldPosition {
                            point: pair[1],
                            ..endpoint
                        };
                        if self.transition_crossing_matches(
                            &hint,
                            from,
                            to,
                            TransitionQuery::Planning(stopped),
                        ) {
                            crossed = true;
                        }
                    }
                    projected.extend(leg.segment.points().iter().skip(1).copied());
                    if !allow_projected_path(&projected) {
                        break;
                    }
                    endpoint = leg.endpoint;
                    if before_crossed && leg.segment.points().len() > 1 {
                        independent = true;
                        break;
                    }
                    let request = GroundStaticJoinRequest {
                        current: endpoint,
                        ..request
                    };
                    pending = leg.continuation_hint.as_ref().and_then(|tail| {
                        self.checked_ground_horizon(tail, request, stopped, &allow_step)
                    });
                    if pending.is_none() && !stopped() {
                        pending = self
                            .plan_route_cancellable(endpoint, request.destination, stopped)
                            .ok()
                            .filter(|raw| {
                                raw.integrity_issue().is_none() && allow_route(endpoint, raw)
                            })
                            .and_then(|raw| {
                                self.checked_ground_horizon(&raw, request, stopped, &allow_step)
                            });
                    }
                }
                let accepted = crossed
                    && independent
                    && proof_assets.current()
                    && hint.assets.current()
                    && !stopped();
                if !accepted {
                    continue;
                }
            }
            if hint.matches(
                request.context,
                request.current.map,
                request.destination,
                request.acceptable_range,
            ) {
                return Some(FloorTransitionSelection {
                    hint,
                    plan: approach,
                    first,
                    measured_via_cost: full_cost,
                    approach_onward_contiguous,
                });
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires WOW_TEST_DATA extracted terrain, MMAP and VMAP"]
    fn recorded_floor_crossing_keeps_exact_evidence_while_planner_uses_floor_cache() {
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
            point: Vec3::new(-5_587.059_6, -509.998_72, 404.373_6),
            orientation: -0.024_966_488,
        };
        let goal = Vec3::new(-5_590.81, -523.344, 399.735);
        let request = GroundStaticJoinRequest {
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
            current,
            destination: goal,
            maximum_step: 0.7,
            acceptable_range: 3.75,
            use_3d_arrival: true,
        };
        let raw = c.plan_route_cancellable(current, goal, &|| false).unwrap();
        let candidate = c
            .plan_late_floor_transition(
                &raw,
                request,
                &|| false,
                |_, _| true,
                |_, _| true,
                (|_, _| true, |_| true),
            )
            .or_else(|| {
                c.plan_floor_transition(
                    &raw,
                    request,
                    &|| false,
                    |_, _| true,
                    |_, _| true,
                    (|_, _| true, |_| true),
                )
            })
            .unwrap();
        let hint = &candidate.hint;
        assert_eq!((hint.upper.polygon, hint.lower.polygon), (2731, 2690));
        // Exact incoming pose, installed targets and budget from the ramp.
        let from = WorldPosition {
            point: Vec3::new(-5_582.370_6, -511.857_03, 404.373_6),
            ..current
        };
        let target = Vec3::new(-5_582.437_5, -512.554_75, 404.373_6);
        let after = Vec3::new(-5_582.499_5, -513.207_5, 404.154_33);
        let points = vec![from.point, target, after];
        let xyz: Vec<_> = points.iter().map(|p| [p.x, p.y, p.z]).collect();
        let surface = c.navigation.as_ref().unwrap().route_surfaces(0, &xyz);
        let mut plan = planned_route(0, goal, points, surface).unwrap();
        plan.replan_at_end = true;
        plan.connector_prefix_len = xyz.len();
        let probe = c.isolated_probe(0.698_238_6);
        probe.install_checked_horizon_route(plan, from.point);
        let movement = probe
            .next_step_with_3d_arrival(from, goal, 3.75, LocomotionMode::Ground, true)
            .unwrap()
            .unwrap();
        let to = WorldPosition {
            point: movement.next,
            ..from
        };
        assert_eq!(to.point, Vec3::new(-5_582.437, -512.552_06, 404.373_6));
        assert!(probe.checked_floor_transition_dispatch(hint, from, to));
        assert!(probe.confirms_floor_transition_crossing(hint, from, to));

        // Hold exactly the mutex shared with a concurrent optional planner.
        // No sleep or dependency on host scheduling.
        let _planner = lock_recover(&c.floors);
        assert!(
            probe
                .transition_contact(from.map, from.point, 0., hint.upper, &|| false)
                .is_none()
        );
        assert!(!probe.confirms_floor_transition_crossing(hint, to, from));
        let wrong_floor = WorldPosition {
            point: Vec3 {
                z: to.point.z - 4.,
                ..to.point
            },
            ..to
        };
        assert!(!probe.confirms_floor_transition_crossing(hint, from, wrong_floor));
        assert!(!c.checked_floor_transition_dispatch(hint, from, to));
        assert!(
            probe.checked_floor_transition_dispatch(hint, from, to),
            "exact checked dispatch lost solely to the shared floor cache"
        );
        assert!(probe.confirms_floor_transition_crossing(hint, from, to));
        probe.clear_route();
        assert!(!probe.checked_floor_transition_dispatch(hint, from, to));
    }

    #[test]
    fn directed_floor_portal_requires_actual_change_to_the_expected_side() {
        let pose = |x, y, z| WorldPosition {
            map: 0,
            point: Vec3::new(x, y, z),
            orientation: 0.,
        };
        let boundary = [Vec3::new(0., -1., 0.), Vec3::new(0., 1., 0.)];
        let a = pose(-1., 0., 0.);
        let b = pose(1., 0., 0.);
        let on = pose(0., 0., 0.);
        let sides = [a.point, b.point];
        assert!(directed_floor_portal_crossing(a, b, boundary, sides));
        assert!(!directed_floor_portal_crossing(b, a, boundary, sides));
        assert!(!directed_floor_portal_crossing(a, on, boundary, sides));
        assert!(!directed_floor_portal_crossing(on, b, boundary, sides));
        assert!(!directed_floor_portal_crossing(a, a, boundary, sides));
        assert!(!directed_floor_portal_crossing(
            pose(-1., 0., 5.),
            pose(1., 0., 5.),
            boundary,
            sides
        ));
        assert!(!directed_floor_portal_crossing(
            pose(-1., 2., 0.),
            pose(1., 2., 0.),
            boundary,
            sides
        ));
    }

    #[test]
    #[ignore = "requires deployed assets; exact production transition selector/crossing contact diagnostic"]
    fn production_transition_selector_actual_directed_contact_evidence() {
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
            point: Vec3::new(-6150.69, 382.66635, 395.54282),
            orientation: 0.11190445,
        };
        let request = GroundStaticJoinRequest {
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
            current,
            destination: Vec3::new(-6058.053, 387.79337, 393.2152),
            maximum_step: 0.7,
            acceptable_range: 0.6,
            use_3d_arrival: true,
        };
        let started = Instant::now();
        let stopped = || started.elapsed() >= Duration::from_secs(12);
        let raw = c
            .plan_route_cancellable(current, request.destination, &stopped)
            .unwrap();
        let actual = c
            .plan_floor_transition(
                &raw,
                request,
                &stopped,
                |_, _| true,
                |_, _| true,
                (|_, _| true, |_| true),
            )
            .expect("actual generated typed transition");
        assert!(actual.hint.proactive, "actual concrete ordinary block");
        assert!(raw.targets(request.destination));
        assert!(!raw.targets(actual.hint.contact.point));
        assert!(actual.first.segment.targets(actual.hint.contact.point));
        assert!(
            !actual.first.segment.targets(request.destination),
            "retired stage-target successor cannot match original target"
        );
        assert_eq!(
            actual.hint.contact.point,
            Vec3::new(-6088.2173, 400.57123, 395.54236)
        );
        assert!(actual.hint.matches(
            request.context,
            current.map,
            request.destination,
            request.acceptable_range
        ));
        assert!(!actual.hint.matches(
            request.context,
            current.map,
            Vec3::new(-6058., 387., 390.),
            request.acceptable_range
        ));
        assert!(
            !actual
                .hint
                .matches(request.context, current.map, request.destination, 3.75)
        );
        eprintln!(
            "PRODUCTION ACTUAL WINNER {:?} upper={:?} lower={:?} via_cost={}",
            actual.hint.contact, actual.hint.upper, actual.hint.lower, actual.measured_via_cost
        );
        let previous_arrival = WorldPosition {
            point: Vec3::new(-6088.643, 400.4882, 395.54227),
            orientation: 0.19255,
            ..current
        };
        assert!(c.reached_floor_transition_contact(&actual.hint, previous_arrival));
        assert!(!c.reached_floor_transition_contact(&actual.hint, current));
        let wrong = WorldPosition {
            point: Vec3::new(
                previous_arrival.point.x,
                previous_arrival.point.y,
                previous_arrival.point.z - 2.,
            ),
            ..previous_arrival
        };
        assert!(!c.reached_floor_transition_contact(&actual.hint, wrong));
        assert!(!actual.hint.matches(
            GroundPreviewContext {
                character: 2,
                ..request.context
            },
            current.map,
            request.destination,
            request.acceptable_range
        ));
        assert!(
            !c.checked_floor_transition_dispatch(
                &actual.hint,
                WorldPosition {
                    point: Vec3::new(-6084.914, 394.22452, 394.47333),
                    ..current
                },
                WorldPosition {
                    point: Vec3::new(-6084.3687, 393.81155, 394.33557),
                    ..current
                }
            ),
            "stored hint cannot certify an actual uninstalled dispatch"
        );
        let file =
            std::env::temp_dir().join(format!("floor-transition-asset-{}", std::process::id()));
        std::fs::write(&file, b"initial").unwrap();
        let identity = crate::terrain::asset_identity(&file).unwrap();
        let mut copy = actual.hint.clone();
        assert!(copy.assets.collect([(file.clone(), identity)]));
        assert!(
            !copy
                .assets
                .collect([(file.clone(), (identity.0 + 1, identity.1))])
        );
        std::fs::write(&file, b"changed asset identity").unwrap();
        assert!(!copy.matches(
            request.context,
            current.map,
            request.destination,
            request.acceptable_range
        ));
        std::fs::remove_file(&file).unwrap();

        let same_floor = WorldPosition {
            point: Vec3::new(-6065.64, 385.51, 393.6),
            orientation: 0.,
            ..current
        };
        let same_request = GroundStaticJoinRequest {
            current: same_floor,
            destination: Vec3::new(-6058.379, 385.14322, 393.05124),
            ..request
        };
        if let Ok(raw) = c.plan_route_cancellable(same_floor, same_request.destination, &|| false) {
            assert!(
                c.plan_floor_transition(
                    &raw,
                    same_request,
                    &|| false,
                    |_, _| true,
                    |_, _| true,
                    (|_, _| true, |_| true)
                )
                .is_none()
            );
        }

        let near = WorldPosition {
            point: Vec3::new(-6094.6045, 399.32593, 395.53906),
            orientation: 0.19,
            ..current
        };
        let stage_request = GroundStaticJoinRequest {
            current: near,
            destination: actual.hint.contact.point,
            acceptable_range: FLOOR_TRANSITION_CONTACT_RANGE,
            ..request
        };
        let raw = c
            .plan_route_cancellable(near, stage_request.destination, &|| false)
            .unwrap();
        let mut proof = c
            .checked_ground_horizon(&raw, stage_request, &|| false, |_, _| true)
            .unwrap();
        assert!(
            proof.endpoint.point.distance(stage_request.destination)
                <= FLOOR_TRANSITION_CONTACT_RANGE
        );
        proof.mark_floor_transition_contact_end(&actual.hint);
        assert!(proof.segment.requires_replan_at_end());
        let points = proof.segment.points();
        let end = *points.last().unwrap();
        let before = points[points.len() - 2];
        let length = end.distance(before);
        let ratio = (length - 0.16) / length;
        let short_point = Vec3::new(
            (end.x - before.x).mul_add(ratio, before.x),
            (end.y - before.y).mul_add(ratio, before.y),
            (end.z - before.z).mul_add(ratio, before.z),
        );
        let short = WorldPosition {
            point: short_point,
            ..near
        };
        assert!(short.point.distance(end) > 0.15);
        assert!(short.point.distance(stage_request.destination) <= FLOOR_TRANSITION_CONTACT_RANGE);
        let probe = c.isolated_probe(0.7);
        probe.install_checked_horizon_route(proof.segment, near.point);
        assert!(!probe.local_connector_end_reached(short, stage_request.destination));
        let next = probe
            .next_step_with_3d_arrival(
                short,
                stage_request.destination,
                FLOOR_TRANSITION_CONTACT_RANGE,
                LocomotionMode::Ground,
                true,
            )
            .unwrap()
            .expect("positive exact stage residual, not early arrival");
        assert!(probe.strictly_clear_ground_step(short, next.next));
        eprintln!(
            "SHORT STAGE CONTACT residual={} next={:?}",
            short.point.distance(end),
            next.next
        );

        eprintln!(
            "PRODUCTION ACTUAL ARRIVAL {:?} identity={:?} expected={:?} contact={}",
            previous_arrival,
            c.ground_surface_identity(previous_arrival),
            actual.hint.upper,
            c.reached_floor_transition_contact(&actual.hint, previous_arrival)
        );
    }
}
