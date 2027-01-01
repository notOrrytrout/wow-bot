//! Shared candidate evidence over existing checked movement. Ordinary/vision
//! comparison observes the legacy preference and can verify one narrowly
//! stronger current arrival. The existing ahead-static fallback shares exact
//! pair admission. No candidate can install a route here; actual adoption
//! retains lane authority and seam rebase/risk/history checks.
use super::{ground_effect_route::GroundRouteRisk, ground_history::Trail};
use wow_navigation::{
    CheckedGroundHorizon, GroundCandidateObservation, GroundContinuationUnknown,
    GroundHorizonDiagnostic, GroundKnownNegativeKind, GroundObservedContinuation,
    GroundStaticJoinRequest,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct CandidateScope {
    pub request: GroundStaticJoinRequest,
    pub movement: u64,
    pub work: u64,
    pub installed_revision: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum CandidateSource {
    Ordinary,
    VisionVia,
    AheadStatic,
    RollingRetained,
    RollingVision,
    RollingRecovery,
    LocalAlternate,
    StaticBypass,
    ProgressConnector,
    Shortcut,
    Entrance,
    FloorTransition,
    TurningDeparture,
    NecessaryRetreat,
    Separation,
    StructuralEscape,
    ShortEscape,
    GeometryFlank,
}
impl CandidateSource {
    fn specialized(self) -> bool {
        matches!(
            self,
            Self::Entrance
                | Self::FloorTransition
                | Self::TurningDeparture
                | Self::NecessaryRetreat
                | Self::Separation
                | Self::StructuralEscape
                | Self::ShortEscape
                | Self::GeometryFlank
        )
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CapturedProvenance {
    OriginalGraphAdvisory,
    Unmapped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CandidateAdmissibility {
    Checked,
    Specialized,
    NoCheckedFirst,
    ProjectedHistory,
    CurrentRisk,
    ScopeMismatch,
    IncompleteProjectedHistory,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct CandidateEvidence {
    scope: CandidateScope,
    source: CandidateSource,
    identity: u64,
    observation: GroundCandidateObservation,
    admissibility: CandidateAdmissibility,
    reverses_checked_strip: bool,
    provenance: CapturedProvenance,
    projected_history_available: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct CandidateAttemptObservation<'a> {
    pub diagnostic: Option<&'a GroundHorizonDiagnostic>,
    pub cancelled: bool,
    pub projected_history_unavailable: bool,
}

impl CandidateEvidence {
    /// Reuse existing strict checked evidence and current pure vetoes. No
    /// geometry or fresh ground support query, and no projected history write.
    pub fn observe(
        scope: CandidateScope,
        source: CandidateSource,
        first: Option<&CheckedGroundHorizon>,
        specialized: bool,
        history: &Trail,
        risk: &GroundRouteRisk,
    ) -> Self {
        Self::observe_diagnostic(
            scope,
            source,
            first,
            specialized,
            history,
            risk,
            CandidateAttemptObservation::default(),
        )
    }

    /// Exact captured attempt evidence. Rejected previews keep their existing
    /// typed diagnostic; missing cache detail never becomes a known blocker.
    pub fn observe_diagnostic(
        scope: CandidateScope,
        source: CandidateSource,
        first: Option<&CheckedGroundHorizon>,
        specialized: bool,
        history: &Trail,
        risk: &GroundRouteRisk,
        attempt: CandidateAttemptObservation<'_>,
    ) -> Self {
        let observation = GroundCandidateObservation::from_checked(
            scope.request,
            first,
            attempt.diagnostic,
            attempt.cancelled,
        );
        let provenance = if first.is_some_and(|proof| proof.segment.directed_corridor().is_some()) {
            CapturedProvenance::OriginalGraphAdvisory
        } else {
            CapturedProvenance::Unmapped
        };
        let identity = first
            .and_then(|h| h.segment.rejection_identity()["identity"].as_u64())
            .unwrap_or(0);
        let mut reverses_checked_strip = false;
        let admissibility = if specialized || source.specialized() {
            CandidateAdmissibility::Specialized
        } else if observation.continuation
            == GroundObservedContinuation::Unknown(GroundContinuationUnknown::ScopeMismatch)
        {
            CandidateAdmissibility::ScopeMismatch
        } else if observation.checked_strips == 0 {
            CandidateAdmissibility::NoCheckedFirst
        } else if attempt.projected_history_unavailable {
            CandidateAdmissibility::IncompleteProjectedHistory
        } else {
            let mut projected = history.clone();
            let mut here = scope.request.current;
            let mut leg = first;
            let mut admissibility = CandidateAdmissibility::Checked;
            for _ in 0..observation.checked_strips {
                let Some(h) = leg else {
                    admissibility = CandidateAdmissibility::ScopeMismatch;
                    break;
                };
                let points = h.segment.points();
                if !risk.allows_route(here, points) {
                    admissibility = CandidateAdmissibility::CurrentRisk;
                    break;
                }
                if projected.returns_checked_horizon(points) {
                    admissibility = CandidateAdmissibility::ProjectedHistory;
                    break;
                }
                reverses_checked_strip |= checked_strip_reverses(&projected, points);
                let Some(next) =
                    projected.projected_exact_suffix(points, here.point, h.endpoint.point)
                else {
                    admissibility = CandidateAdmissibility::ScopeMismatch;
                    break;
                };
                projected = next;
                here = h.endpoint;
                leg = h.prepared.as_deref();
            }
            admissibility
        };
        Self {
            scope,
            source,
            identity,
            observation,
            admissibility,
            reverses_checked_strip,
            provenance,
            projected_history_available: !attempt.projected_history_unavailable,
        }
    }

    /// Existing ahead-static mechanism requires exact, nonreturning,
    /// nonreversing positive first and second strips. This is not a global
    /// reversal ban or a route-selection rule for other callers.
    pub fn admits_ahead_prefix(self) -> bool {
        self.source == CandidateSource::AheadStatic
            && self.is_checked()
            && self.observation.checked_strips == 1
            && !self.reverses_checked_strip
    }

    /// Rebuild the shared evidence for the supplied exact pair, so stored
    /// summaries or route hashes cannot authorize a different proof.
    pub fn current_exact_ahead_pair(
        scope: CandidateScope,
        first: &CheckedGroundHorizon,
        history: &Trail,
        risk: &GroundRouteRisk,
    ) -> Option<Self> {
        let evidence = Self::observe(
            scope,
            CandidateSource::AheadStatic,
            Some(first),
            false,
            history,
            risk,
        );
        (evidence.is_checked()
            && evidence.observation.checked_strips == 2
            && !evidence.reverses_checked_strip
            && first.captured_assets_current()
            && first
                .prepared
                .as_ref()
                .is_some_and(|next| next.prepared.is_none() && next.captured_assets_current()))
        .then_some(evidence)
    }

    pub fn admits_directed_rejoin(self) -> bool {
        self.is_checked()
            && self.observation.checked_strips >= 2
            && !self.reverses_checked_strip
            && matches!(
                self.observation.continuation,
                GroundObservedContinuation::PositiveTail | GroundObservedContinuation::Arrived
            )
    }

    pub fn admits_ordinary_incumbent(self) -> bool {
        self.is_checked() && !self.reverses_checked_strip
    }

    /// The blocked edge begins after the checked strip. It provides no
    /// authority for an onward move or a directed rejoin.
    pub fn admits_static_prefix(self) -> bool {
        self.source == CandidateSource::RollingRetained
            && self.admits_ordinary_incumbent()
            && self.observation.checked_strips == 1
            && matches!(self.observation.continuation,
                GroundObservedContinuation::KnownNegative(key)
                    if key.kind == GroundKnownNegativeKind::StaticBlocked
                        && Some(key.from) == self.observation.endpoint)
    }

    /// A fresh ordinary vision candidate has no verified continuation yet.
    /// Keep it independently usable while comparing an exact static bypass.
    pub(super) fn has_unverified_vision_tail(self) -> bool {
        self.source == CandidateSource::VisionVia
            && self.admits_ordinary_incumbent()
            && self.observation.checked_strips == 1
            && matches!(
                self.observation.continuation,
                GroundObservedContinuation::Unknown(GroundContinuationUnknown::NotExamined)
                    | GroundObservedContinuation::KnownNegative(_)
            )
    }

    fn is_checked(self) -> bool {
        self.admissibility == CandidateAdmissibility::Checked
            && self.observation.checked_strips > 0
            && !matches!(
                self.observation.continuation,
                GroundObservedContinuation::Cancelled
            )
    }

    pub fn summary(self) -> serde_json::Value {
        serde_json::json!({
            "source": format!("{:?}",self.source), "identity": self.identity,
            "observation": self.observation, "admissibility": format!("{:?}",self.admissibility),
            "meaningful_reverse":self.reverses_checked_strip,
            "captured_directed_provenance":format!("{:?}",self.provenance),
            "scope":{"movement_id":self.scope.movement,"work_id":self.scope.work,
                "revision":self.scope.installed_revision,"origin":self.scope.request.current,
                "goal":self.scope.request.destination,"range":self.scope.request.acceptable_range,
                "use_3d":self.scope.request.use_3d_arrival,"context":{"character":self.scope.request.context.character,"stamp":self.scope.request.context.stamp}},
            "asset_basis":"captured_not_revalidated_by_observation",
            "risk_basis":"captured_worker_snapshot",
            "history_basis":if self.projected_history_available {"captured_worker_history_with_required_projection"} else {"incoming_projection_unavailable"},
            "movement_authority":false
        })
    }
}

fn checked_strip_reverses(trail: &Trail, points: &[super::Vec3]) -> bool {
    let mut projected = trail.clone();
    for edge in points.windows(2) {
        if projected.reverses_handoff(edge) {
            return true;
        }
        projected.observe(edge[1]);
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ComparisonReason {
    ScopeMismatch,
    IncumbentSpecialized,
    NoCheckedChallenger,
    ChallengerArrivedBeyondKnownNegative,
    IncomparableKeepIncumbent,
    StableInitial,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Comparison {
    pub challenger_preferred: bool,
    pub reason: ComparisonReason,
}
impl Comparison {
    pub fn summary(self) -> serde_json::Value {
        serde_json::json!({"challenger_preferred":self.challenger_preferred,"reason":format!("{:?}",self.reason)})
    }
}

/// Incumbent remains independently usable when a challenger is unknown or
/// incomparable. Arrived versus one concretely rejected continuation is the
/// only stronger relation available from this *observed* legacy evidence.
/// PositiveTail alone is not evidence of crossing/avoiding that rejected
/// edge. Directed relative proof and current actual adoption are later steps.
pub(super) fn compare(incumbent: &CandidateEvidence, challenger: &CandidateEvidence) -> Comparison {
    let keep = |reason| Comparison {
        challenger_preferred: false,
        reason,
    };
    if incumbent.scope != challenger.scope {
        return keep(ComparisonReason::ScopeMismatch);
    }
    if incumbent.admissibility == CandidateAdmissibility::Specialized {
        return keep(ComparisonReason::IncumbentSpecialized);
    }
    if incumbent.admissibility == CandidateAdmissibility::IncompleteProjectedHistory
        || challenger.admissibility == CandidateAdmissibility::IncompleteProjectedHistory
    {
        return keep(ComparisonReason::IncomparableKeepIncumbent);
    }
    if !challenger.is_checked() {
        return keep(ComparisonReason::NoCheckedChallenger);
    }
    if !incumbent.is_checked() {
        return Comparison {
            challenger_preferred: true,
            reason: ComparisonReason::StableInitial,
        };
    }
    if matches!(
        incumbent.observation.continuation,
        GroundObservedContinuation::KnownNegative(_)
    ) && challenger.observation.continuation == GroundObservedContinuation::Arrived
    {
        return Comparison {
            challenger_preferred: true,
            reason: ComparisonReason::ChallengerArrivedBeyondKnownNegative,
        };
    }
    keep(ComparisonReason::IncomparableKeepIncumbent)
}

/// The existing checked first strip remains useful when its continuation
/// is simply unknown. A typed, current negative is not an unexamined hint.
fn progress_connector_without_negative(outcome: GroundObservedContinuation) -> bool {
    matches!(
        outcome,
        GroundObservedContinuation::Arrived
            | GroundObservedContinuation::PositiveTail
            | GroundObservedContinuation::Unknown(
                GroundContinuationUnknown::NotExamined | GroundContinuationUnknown::Incomplete
            )
    )
}

/// A progress connector's known-negative continuation cannot be hidden by
/// truncating the same prefix. Require an independently checked departure
/// from the actual blocked contact, distinct from its rejected first leg.
fn checked_chain_departure_from_negative(
    mut leg: &CheckedGroundHorizon,
    negative: wow_navigation::GroundKnownNegativeKey,
) -> bool {
    for _ in 0..4 {
        if leg.segment.points().first() == Some(&negative.from.point)
            && leg
                .segment
                .points()
                .get(1)
                .is_some_and(|p| *p != negative.to && *p != negative.from.point)
        {
            return true;
        }
        let Some(next) = leg.prepared.as_deref() else {
            return false;
        };
        leg = next;
    }
    false
}

/// Prepare an ordinary successor from the exact endpoint, not from the raw
/// end of a mesh hint. Projected history only vetoes this candidate; the
/// installed cursor must still reach and rebase at the real seam.
/// This search uses the caller's existing worker budget and never authorizes
/// a separating step or transfers a blocker to the present actor position.
pub(super) fn verified_onward(
    controller: &wow_navigation::MovementController,
    scope: CandidateScope,
    first: &CheckedGroundHorizon,
    trail: &Trail,
    risk: &GroundRouteRisk,
    allow_local_alternate: bool,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<CheckedGroundHorizon> {
    let request = scope.request;
    let initial = GroundCandidateObservation::from_checked(request, Some(first), None, stop());
    if initial.checked_strips != 1
        || !first.segment.requires_replan_at_end()
        || !first.captured_assets_current()
        || stop()
    {
        return None;
    }
    let key = match initial.continuation {
        GroundObservedContinuation::KnownNegative(key)
            if key.from == first.endpoint
                && controller.candidate_continuation_assets_current(
                    request,
                    first,
                    initial.continuation,
                ) =>
        {
            Some(key)
        }
        GroundObservedContinuation::Unknown(GroundContinuationUnknown::NotExamined) => None,
        _ => return None,
    };
    let allowed = |from, next| risk.allows_step(from, next);
    let valid = |chain: &CheckedGroundHorizon| {
        let e = CandidateEvidence::observe(
            scope,
            CandidateSource::Ordinary,
            Some(chain),
            false,
            trail,
            risk,
        );
        !stop()
            && e.admits_ordinary_incumbent()
            && e.observation.checked_strips >= 2
            && key.is_none_or(|k| checked_chain_departure_from_negative(chain, k))
            && matches!(
                e.observation.continuation,
                GroundObservedContinuation::Arrived | GroundObservedContinuation::PositiveTail
            )
            && controller.candidate_continuation_assets_current(
                request,
                chain,
                e.observation.continuation,
            )
    };
    let mut prepared = first.clone();
    if controller.prepare_ground_continuation(&mut prepared, request, stop, allowed)
        && valid(&prepared)
    {
        return Some(prepared);
    }
    if !allow_local_alternate || stop() {
        return None;
    }
    let projected = trail.projected_exact_suffix(
        first.segment.points(),
        request.current.point,
        first.endpoint.point,
    )?;
    let next_request = GroundStaticJoinRequest {
        current: first.endpoint,
        ..request
    };
    let mut found = None;
    controller.local_ground_alternate(next_request, stop, |raw| {
        if stop()
            || projected.returns(raw.points())
            || !risk.allows_route(next_request.current, raw.points())
        {
            return false;
        }
        let Some(next) = controller.checked_ground_horizon(raw, next_request, stop, allowed) else {
            return false;
        };
        if next
            .segment
            .points()
            .get(1)
            .is_none_or(|&p| !projected.allows_replacement_step(first.endpoint.point, p))
        {
            return false;
        }
        let mut chain = first.clone();
        chain.prepared = Some(Box::new(next));
        if !valid(&chain) {
            return false;
        }
        found = Some(chain);
        true
    });
    found.filter(|_| !stop())
}

/// Compare the actual checked distance to the same directed surface entry.
/// Long routes can exceed the goal-opening graph window. A shared polygon
/// alone is ambiguous, so require identical ordered edges to the same goal,
/// the same checked surface sequence and an unambiguous terminal occurrence.
/// Corridor lengths only break ties between independently admissible chains.
fn shorter_shared_approach(
    request: GroundStaticJoinRequest,
    old: &CheckedGroundHorizon,
    new: &CheckedGroundHorizon,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<bool> {
    let a = old.segment.directed_corridor()?;
    let b = new.segment.directed_corridor()?;
    let same_route = a.len() == b.len()
        && a.first()?.requested_origin == request.current.point
        && b.first()?.requested_origin == request.current.point
        && a.last()?.requested_goal == request.destination
        && b.last()?.requested_goal == request.destination
        && a.iter().zip(b).all(|(x, y)| {
            !stop()
                && x.source == y.source
                && x.map == y.map
                && x.start == y.start
                && x.goal == y.goal
                && x.assets_current()
                && y.assets_current()
                && x.edges.len() == y.edges.len()
                && x.edges.iter().zip(&y.edges).all(|(p, q)| {
                    p.from == q.from
                        && p.to == q.to
                        && p.boundary == q.boundary
                        && p.estimated_weighted_cost == q.estimated_weighted_cost
                })
        });
    if !same_route {
        return None;
    }
    let entries = |mut h: &CheckedGroundHorizon| {
        let original = h.segment.directed_corridor()?;
        let mut arc = 0.;
        let mut seen = Vec::new();
        let mut start = request.current.point;
        loop {
            let points = h.segment.points();
            let contacts = h.segment.checked_segment_surfaces()?;
            if stop()
                || points.first() != Some(&start)
                || points.len() != contacts.len()
                || !std::ptr::eq(original, h.segment.directed_corridor()?)
            {
                return None;
            }
            for (edge, surface) in points.windows(2).zip(contacts.iter().skip(1)) {
                arc += edge[0].distance(edge[1]);
                let id = surface.as_ref()?.identity;
                if seen.last().is_none_or(|(prior, _)| *prior != id) {
                    seen.push((id, arc));
                }
            }
            start = h.endpoint.point;
            let Some(next) = h.prepared.as_deref() else {
                break;
            };
            h = next;
        }
        Some(seen)
    };
    let before = entries(old)?;
    let after = entries(new)?;
    let (end, distance) = *before.last()?;
    if before.len() < 2
        || !before.iter().map(|x| x.0).eq(after.iter().map(|x| x.0))
        || a.iter()
            .flat_map(|leg| &leg.edges)
            .filter(|edge| edge.to.identity == end)
            .count()
            != 1
    {
        return None;
    }
    let path = |legs: &[wow_navigation::detour::DirectedCorridor]| {
        legs.iter().fold((0., 0.), |(l, w), leg| {
            (l + leg.geometric_length, w + leg.geometric_weighted_cost)
        })
    };
    let (old_length, old_cost) = path(a);
    let (length, cost) = path(b);
    Some(after.last()?.1 < distance && length < old_length && cost < old_cost)
}

/// Compare confirmed onward chains using the existing directed portal cost
/// at their checked endpoint. The graph is used only to rank strict proofs;
/// an unresolved or equal comparison keeps the previous checked candidate.
pub(super) fn better_onward(
    controller: &wow_navigation::MovementController,
    request: GroundStaticJoinRequest,
    old: &CheckedGroundHorizon,
    new: &CheckedGroundHorizon,
    stop: &(dyn Fn() -> bool + Sync),
) -> bool {
    let endpoint = |first: &CheckedGroundHorizon| {
        let a = GroundCandidateObservation::from_checked(request, Some(first), None, stop());
        let p = a.endpoint?;
        if !matches!(
            a.continuation,
            GroundObservedContinuation::Arrived | GroundObservedContinuation::PositiveTail
        ) || !controller.candidate_continuation_assets_current(request, first, a.continuation)
        {
            return None;
        }
        let mut leg = Some(first);
        let mut cost = 0.;
        let mut surface = None;
        let mut here = request.current;
        while let Some(h) = leg {
            cost += h.segment.measurements(here)?.planned_polyline.three_d_yards;
            here = h.endpoint;
            surface = h
                .segment
                .checked_segment_surfaces()?
                .last()
                .copied()
                .flatten();
            leg = h.prepared.as_deref();
        }
        // The graph is indexed by mesh height. The strict strip contains
        // both the physical endpoint and the exact asset-backed MMAP surface.
        // Use the mesh reference for topology only. It never changes a step.
        let surface = surface?;
        let mesh = super::Vec3 {
            z: surface.height,
            ..p.point
        };
        if controller.ground_surface_identity(p) != Some(surface.identity)
            || controller.ground_surface_identity(wow_domain::WorldPosition { point: mesh, ..p })
                != Some(surface.identity)
        {
            return None;
        }
        Some((mesh, cost, a.continuation))
    };
    let Some((target, prefix, outcome)) = endpoint(new) else {
        return false;
    };
    let observed = GroundCandidateObservation::from_checked(request, Some(old), None, stop());
    if observed.checked_strips == 1 && old.captured_assets_current() && !stop() {
        match observed.continuation {
            GroundObservedContinuation::Unknown(GroundContinuationUnknown::NotExamined) => {
                return true;
            }
            GroundObservedContinuation::KnownNegative(_) => {
                return controller.candidate_continuation_assets_current(
                    request,
                    old,
                    observed.continuation,
                );
            }
            _ => {}
        }
    }
    let Some((other, previous, before)) = endpoint(old) else {
        return false;
    };
    if outcome == GroundObservedContinuation::Arrived
        || before == GroundObservedContinuation::Arrived
    {
        return !stop() && outcome == GroundObservedContinuation::Arrived && before != outcome;
    }
    if shorter_shared_approach(request, old, new, stop) == Some(true) {
        return !stop() && checked_chain_assets_current(old) && checked_chain_assets_current(new);
    }
    let ranked = controller.rank_goal_openings(
        request.current,
        request.destination,
        request.acceptable_range,
        None,
        &[other, target],
        stop,
    );
    let remaining = |point| {
        ranked
            .iter()
            .find(|r| {
                r.point == point
                    && r.connection == wow_navigation::detour::GoalConnection::Connected
            })?
            .connected_route_cost
    };
    remaining(other)
        .zip(remaining(target))
        .is_some_and(|(a, b)| b < a && b + prefix < a + previous)
        && !stop()
        && checked_chain_assets_current(old)
        && checked_chain_assets_current(new)
}

/// Ordinary progress connectors may keep an unknown tail, but must not take
/// ownership merely to walk to a *known* blocked seam. A future negative
/// witness never authorizes the specialized recovery at the current pose.
pub(super) fn admit_progress_connector_onward(
    controller: &wow_navigation::MovementController,
    scope: CandidateScope,
    proof: &mut CheckedGroundHorizon,
    trail: &Trail,
    risk: &GroundRouteRisk,
    allow_local_alternate: bool,
    stop: &(dyn Fn() -> bool + Sync),
) -> bool {
    let initial =
        GroundCandidateObservation::from_checked(scope.request, Some(proof), None, stop());
    let GroundObservedContinuation::KnownNegative(_) = initial.continuation else {
        return progress_connector_without_negative(initial.continuation);
    };
    if !controller.candidate_continuation_assets_current(scope.request, proof, initial.continuation)
    {
        return false;
    }
    // Do not erase the captured negative or add predicted steps to actual
    // history. Only independently checked, distinct onward movement can
    // supersede the negative in this candidate's cache.
    let Some(prepared) = verified_onward(
        controller,
        scope,
        proof,
        trail,
        risk,
        allow_local_alternate,
        stop,
    ) else {
        return false;
    };
    *proof = prepared;
    true
}

pub(super) fn checked_chain_assets_current(mut first: &CheckedGroundHorizon) -> bool {
    // Match the existing continuation preparation/observation limit.
    for _ in 0..4 {
        if !first.captured_assets_current() {
            return false;
        }
        let Some(next) = first.prepared.as_deref() else {
            return true;
        };
        first = next;
    }
    false
}

/// Scoped preference for an already published ordinary rolling incumbent.
/// A reversing generic recovery is not by itself stronger evidence; this is
/// deliberately not a permission rule or a global reversal veto.
pub(super) fn keep_published_ordinary_over_reversal(
    controller: &wow_navigation::MovementController,
    scope: CandidateScope,
    incumbent: &CheckedGroundHorizon,
    challenger: &CheckedGroundHorizon,
    history: &Trail,
    risk: &GroundRouteRisk,
) -> bool {
    let old = CandidateEvidence::observe(
        scope,
        CandidateSource::Ordinary,
        Some(incumbent),
        false,
        history,
        risk,
    );
    let new = CandidateEvidence::observe(
        scope,
        CandidateSource::RollingRecovery,
        Some(challenger),
        false,
        history,
        risk,
    );
    incumbent.continuation_hint.is_some()
        && old.admits_ordinary_incumbent()
        && new.is_checked()
        && new.reverses_checked_strip
        && !compare(&old, &new).challenger_preferred
        && controller.candidate_continuation_assets_current(
            scope.request,
            incumbent,
            old.observation.continuation,
        )
        && controller.candidate_continuation_assets_current(
            scope.request,
            challenger,
            new.observation.continuation,
        )
}

/// Stable source+exact candidate identity for candidates without a current
/// incumbent. No distance or point-count rank and no timing-dependent tie.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CandidateIdentity {
    pub source: CandidateSource,
    pub identity: u64,
}
impl CandidateIdentity {
    pub fn summary(self) -> serde_json::Value {
        serde_json::json!({"source":format!("{:?}",self.source),"identity":self.identity})
    }
}

pub(super) fn choose_initial(
    candidates: &[CandidateEvidence],
    scope: CandidateScope,
) -> Option<CandidateIdentity> {
    candidates
        .iter()
        .filter(|c| c.scope == scope && c.is_checked())
        .min_by_key(|c| (c.source, c.identity))
        .map(|c| CandidateIdentity {
            source: c.source,
            identity: c.identity,
        })
}

/// Extend only the already admitted exact raw hints, never generate another
/// route. Each next strip remains a projected veto until its actual seam.
fn extend_existing_candidate(
    controller: &wow_navigation::MovementController,
    scope: CandidateScope,
    first: &CheckedGroundHorizon,
    history: &Trail,
    risk: &GroundRouteRisk,
    stop: &(dyn Fn() -> bool + Sync),
    capture_obstruction: bool,
) -> Option<CheckedGroundHorizon> {
    extend_existing_candidate_with_end(
        controller,
        scope,
        first,
        history,
        risk,
        stop,
        capture_obstruction,
    )
    .map(|(chain, _)| chain)
}

/// Return an independently observed unsupported terminal separately from the
/// existing continuation classification. A bounded/cancelled extension does
/// not become a failed direction and a positive tail does not mean arrival.
fn extend_existing_candidate_with_end(
    controller: &wow_navigation::MovementController,
    scope: CandidateScope,
    first: &CheckedGroundHorizon,
    history: &Trail,
    risk: &GroundRouteRisk,
    stop: &(dyn Fn() -> bool + Sync),
    capture_obstruction: bool,
) -> Option<(
    CheckedGroundHorizon,
    Option<wow_navigation::GroundUnsupportedEnd>,
)> {
    let mut unsupported = None;
    let mut projected = history.clone();
    let mut here = scope.request.current;
    let mut leg = first.clone();
    let mut chain = Vec::with_capacity(4);
    for _ in 0..4 {
        if stop() || !leg.captured_assets_current() {
            return None;
        }
        let existing = leg.prepared.take();
        let request = GroundStaticJoinRequest {
            current: here,
            ..scope.request
        };
        let observation =
            GroundCandidateObservation::from_checked(request, Some(&leg), None, false);
        if observation.checked_strips != 1
            || observation.continuation
                == GroundObservedContinuation::Unknown(GroundContinuationUnknown::ScopeMismatch)
            || projected.returns_checked_horizon(leg.segment.points())
            || !risk.allows_route(here, leg.segment.points())
        {
            return None;
        }
        projected = projected.projected_exact_suffix(
            leg.segment.points(),
            here.point,
            leg.endpoint.point,
        )?;
        here = leg.endpoint;
        let hint = leg.continuation_hint.clone();
        chain.push(leg);
        if let Some(next) = existing {
            unsupported = None;
            leg = *next;
            continue;
        }
        if matches!(
            observation.continuation,
            GroundObservedContinuation::Arrived | GroundObservedContinuation::KnownNegative(_)
        ) || chain.len() == 4
        {
            break;
        }
        let Some(hint) = hint else {
            break;
        };
        let next_request = GroundStaticJoinRequest {
            current: here,
            ..scope.request
        };
        let mut diagnostic = wow_navigation::GroundHorizonDiagnostic::default();
        let next = if capture_obstruction {
            controller.checked_ground_horizon_observed(
                &hint,
                next_request,
                stop,
                |from, to| risk.allows_step(from, to),
                &mut diagnostic,
            )
        } else {
            controller.checked_ground_horizon(&hint, next_request, stop, |from, to| {
                risk.allows_step(from, to)
            })
        };
        unsupported = diagnostic
            .unsupported_end()
            .filter(|end| next.as_ref().map_or(here, |leg| leg.endpoint) == end.from())
            .cloned();
        let Some(next) = next else {
            if capture_obstruction
                && !stop()
                && let Some(last) = chain.last_mut()
            {
                let retained = last.retain_zero_directed_obstruction(next_request, &diagnostic);
                let prefix_retained =
                    last.retain_zero_supported_prefix_blocker(next_request, &diagnostic);
                if prefix_retained {
                    tracing::trace!(?here, prefix= ?diagnostic.supported_prefix_blocker().map(|b|b.summary()),"retained independent supported-prefix body evidence");
                    #[cfg(test)]
                    eprintln!(
                        "SUPPORTED_PREFIX_BODY retained {}",
                        diagnostic.supported_prefix_blocker().unwrap().summary()
                    );
                }
                tracing::trace!(?here, ?diagnostic.stage, ?diagnostic.step_reason, retained, "checked chain extension ended");
                #[cfg(test)]
                eprintln!(
                    "chain extension ended at {:?} stage={:?} reason={:?} checked_steps={} typed={retained}",
                    here.point, diagnostic.stage, diagnostic.step_reason, diagnostic.checked_steps
                );
            }
            break;
        };
        leg = next;
    }
    if stop() {
        return None;
    }
    let mut next = None;
    for mut leg in chain.into_iter().rev() {
        leg.prepared = next;
        next = Some(Box::new(leg));
    }
    next.map(|leg| (*leg, unsupported))
}

/// A specific completed failure at the end of a checked incumbent. Static
/// obstruction already has an exact typed negative. Unbracketed support loss
/// remains separate advisory evidence, never a new general negative class.
pub(super) enum FarContinuationFailure {
    Unsupported(Box<wow_navigation::GroundUnsupportedEnd>),
    StaticBlocked(wow_navigation::GroundKnownNegativeKey),
}

impl FarContinuationFailure {
    pub(super) fn from(&self) -> wow_domain::WorldPosition {
        match self {
            Self::Unsupported(end) => end.from(),
            Self::StaticBlocked(key) => key.from,
        }
    }

    pub(super) fn to(&self) -> wow_domain::Vec3 {
        match self {
            Self::Unsupported(end) => end.to(),
            Self::StaticBlocked(key) => key.to,
        }
    }

    pub(super) fn scope_name(&self) -> &'static str {
        match self {
            Self::Unsupported(_) => "exact_unsupported_terminal_not_bracketed_hole",
            Self::StaticBlocked(_) => "exact_static_blocked_terminal",
        }
    }

    fn revalidate(
        &self,
        controller: &wow_navigation::MovementController,
        request: GroundStaticJoinRequest,
        chain: &CheckedGroundHorizon,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> bool {
        match self {
            Self::Unsupported(end) => controller.revalidate_unsupported_end(request, end, stop),
            Self::StaticBlocked(key) => {
                let mut checked = chain.clone();
                let expected = GroundObservedContinuation::KnownNegative(*key);
                controller.revalidate_candidate_continuation(request, &mut checked, expected, stop)
                    && controller.candidate_continuation_assets_current(request, &checked, expected)
            }
        }
    }
}

/// Inspect the checked incumbent only in the existing optional work budget.
/// A failure is retained only for the exact current checked terminal, not a
/// whole direction, polygon or hypothetical actual movement history.
pub(super) fn inspect_failed_far_continuation(
    controller: &wow_navigation::MovementController,
    scope: CandidateScope,
    first: &CheckedGroundHorizon,
    history: &Trail,
    risk: &GroundRouteRisk,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<(CheckedGroundHorizon, FarContinuationFailure)> {
    let (chain, end) =
        extend_existing_candidate_with_end(controller, scope, first, history, risk, stop, true)?;
    let evidence = CandidateEvidence::observe(
        scope,
        CandidateSource::Ordinary,
        Some(&chain),
        false,
        history,
        risk,
    );
    let failed = match evidence.observation.continuation {
        GroundObservedContinuation::KnownNegative(key)
            if key.kind == GroundKnownNegativeKind::StaticBlocked
                && controller.candidate_continuation_assets_current(
                    scope.request,
                    &chain,
                    GroundObservedContinuation::KnownNegative(key),
                ) =>
        {
            FarContinuationFailure::StaticBlocked(key)
        }
        GroundObservedContinuation::Arrived | GroundObservedContinuation::KnownNegative(_) => {
            return None;
        }
        _ => FarContinuationFailure::Unsupported(Box::new(end?)),
    };
    (evidence.admits_ordinary_incumbent()
        && evidence.observation.endpoint == Some(failed.from())
        && checked_chain_assets_current(&chain)
        && !stop())
    .then_some((chain, failed))
}

type CheckedContact = (
    wow_domain::Vec3,
    Option<wow_navigation::detour::SurfaceIdentity>,
);

/// The proposed distant contact must be on the actual checked alternative,
/// not just in its raw A* via list, and the worker must check onward movement
/// beyond it. Use the actual checked surface and contact, rather than a
/// raw corridor digest: different contacts can use the same wide portal.
fn reached_distinct_contact(
    old: &[CheckedContact],
    new: &[CheckedContact],
    contact: wow_domain::Vec3,
    surface: wow_navigation::detour::SurfaceIdentity,
    maximum_step: f32,
) -> bool {
    let planar = |a: wow_domain::Vec3, b: wow_domain::Vec3| (a.x - b.x).hypot(a.y - b.y);
    if !maximum_step.is_finite()
        || maximum_step <= 0.
        || old.iter().any(|(p, _)| planar(*p, contact) <= maximum_step)
    {
        return false;
    }
    new.iter().enumerate().any(|(i, (p, support))| {
        *support == Some(surface)
            && planar(*p, contact) <= maximum_step
            && new[i..]
                .windows(2)
                .map(|pair| pair[0].0.distance(pair[1].0))
                .sum::<f32>()
                > maximum_step
    })
}

fn checked_chain_points(first: &CheckedGroundHorizon) -> Option<Vec<CheckedContact>> {
    let mut chain = Vec::new();
    let mut leg = first;
    for i in 0..4 {
        chain.extend(
            leg.segment
                .points()
                .iter()
                .copied()
                .zip(
                    leg.segment
                        .checked_segment_surfaces()?
                        .iter()
                        .map(|s| s.map(|s| s.identity)),
                )
                .skip(usize::from(i != 0)),
        );
        let Some(next) = leg.prepared.as_deref() else {
            return Some(chain);
        };
        leg = next;
    }
    None
}

/// Scoped comparison against a completed unsupported end, not a new general
/// KnownNegative kind. A checked departure through a distinct own-ground
/// contact beyond the failed range must have an independently checked
/// successor. It is only a usable prefix; unexamined tail stays unexamined.
pub(super) struct FarContinuationComparison<'a> {
    pub scope: CandidateScope,
    pub incumbent: &'a CheckedGroundHorizon,
    pub failed: &'a FarContinuationFailure,
    pub via: wow_domain::Vec3,
}

pub(super) fn prove_distinct_far_continuation(
    controller: &wow_navigation::MovementController,
    comparison: FarContinuationComparison<'_>,
    first: &CheckedGroundHorizon,
    history: &Trail,
    risk: &GroundRouteRisk,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<CheckedGroundHorizon> {
    let FarContinuationComparison {
        scope,
        incumbent: old,
        failed: end,
        via,
    } = comparison;
    let request = scope.request;
    let from = request.current.point;
    let planar = |p: wow_domain::Vec3| (p.x - from.x).hypot(p.y - from.y);
    if stop() || planar(via) < planar(end.to()) {
        return None;
    }
    let surface = controller.ground_surface_identity(wow_domain::WorldPosition {
        point: via,
        ..request.current
    })?;
    let (mut chain, terminal) =
        extend_existing_candidate_with_end(controller, scope, first, history, risk, stop, true)?;
    let evidence = CandidateEvidence::observe(
        scope,
        CandidateSource::VisionVia,
        Some(&chain),
        false,
        history,
        risk,
    );
    if terminal.is_some()
        || !evidence.admits_ordinary_incumbent()
        || !(evidence.observation.continuation == GroundObservedContinuation::Arrived
            || (evidence.observation.checked_strips == 4
                && evidence.observation.continuation == GroundObservedContinuation::PositiveTail))
        || !checked_chain_assets_current(old)
        || !checked_chain_assets_current(&chain)
    {
        return None;
    }
    let old_points = checked_chain_points(old)?;
    let points = checked_chain_points(&chain)?;
    // The projected contact lies beyond the rejected range, and its actual
    // checked successor—not a longer or shorter raw graph cost—is required.
    // An alternate can be shorter; do not reward extra travel.
    if !reached_distinct_contact(&old_points, &points, via, surface, request.maximum_step)
        || !end.revalidate(controller, request, old, stop)
        || !controller.rebase_checked_ground_horizon(&mut chain, request.current)
        || !checked_chain_assets_current(&chain)
        || stop()
    {
        return None;
    }
    Some(chain)
}

#[cfg(test)]
pub(super) fn assert_normal_separation_scope(
    controller: &wow_navigation::MovementController,
    scope: CandidateScope,
    first: &CheckedGroundHorizon,
    history: &Trail,
    risk: &GroundRouteRisk,
    stop: &(dyn Fn() -> bool + Sync),
) {
    let old = extend_existing_candidate(controller, scope, first, history, risk, stop, true)
        .expect("actual current retained chain");
    let observed = GroundCandidateObservation::from_checked(scope.request, Some(&old), None, false);
    let GroundObservedContinuation::KnownNegative(key) = observed.continuation else {
        panic!("actual retained separation required")
    };
    assert_eq!(key.kind, GroundKnownNegativeKind::SeparationOnly);
    let contacts = controller
        .separation_portal_normal_contacts(scope.request, &old, stop)
        .expect("current exact finite contacts");
    assert!(!contacts.is_empty());
    assert!(
        contacts
            .iter()
            .all(|p| *p != key.from.point && *p != key.to)
    );
    for wrong in [scope.request; 4]
        .into_iter()
        .enumerate()
        .map(|(i, mut r)| {
            match i {
                0 => r.context.stamp.ownership = r.context.stamp.ownership.next(),
                1 => r.current.point.z += 3.,
                2 => r.destination.x += 1.,
                _ => r.acceptable_range += 1.,
            };
            r
        })
    {
        assert!(
            controller
                .separation_portal_normal_contacts(wrong, &old, stop)
                .is_none()
        );
    }
    assert!(
        controller
            .separation_portal_normal_contacts(scope.request, &old, &|| true)
            .is_none()
    );
}

pub(super) struct VerifiedArrivalPreference {
    pub prefer_alternate: bool,
    pub proof: CheckedGroundHorizon,
    negative: CheckedGroundHorizon,
    pub ordinary: CandidateEvidence,
    pub alternate: CandidateEvidence,
}

impl VerifiedArrivalPreference {
    /// Both original complete proof chains must still be current at readiness.
    /// No geometry query: the earlier bounded physical revalidation owns that.
    pub fn current_tokens(
        &self,
        controller: &wow_navigation::MovementController,
        request: GroundStaticJoinRequest,
    ) -> bool {
        let (ordinary, alternate) = if self.prefer_alternate {
            (&self.negative, &self.proof)
        } else {
            (&self.proof, &self.negative)
        };
        controller.candidate_continuation_assets_current(
            request,
            ordinary,
            self.ordinary.observation.continuation,
        ) && controller.candidate_continuation_assets_current(
            request,
            alternate,
            self.alternate.observation.continuation,
        )
    }
}

/// Pending optional preference. The legacy selector/cache remain untouched
/// until this exact pair is current and ready to replace the selected proof.
pub(super) struct StagedArrivalPreference {
    pub ordinary: wow_navigation::PlannedRoute,
    pub alternate: wow_navigation::PlannedRoute,
    pub alternate_via: super::Vec3,
    pub legacy_preferred: bool,
    pub verified: VerifiedArrivalPreference,
    pub elapsed_us: u128,
}

impl StagedArrivalPreference {
    pub fn current_choice(
        &self,
        controller: &wow_navigation::MovementController,
        request: GroundStaticJoinRequest,
        selected: Option<&(Option<super::Vec3>, wow_navigation::PlannedRoute)>,
        stopped: bool,
    ) -> Option<(Option<super::Vec3>, &wow_navigation::PlannedRoute)> {
        let legacy = if self.legacy_preferred {
            (Some(self.alternate_via), &self.alternate)
        } else {
            (None, &self.ordinary)
        };
        if stopped
            || !selected.is_some_and(|(via, plan)| *via == legacy.0 && plan == legacy.1)
            || !self.verified.current_tokens(controller, request)
        {
            return None;
        }
        Some(if self.verified.prefer_alternate {
            (Some(self.alternate_via), &self.alternate)
        } else {
            (None, &self.ordinary)
        })
    }
}

/// Only a strong exact arrival-versus-negative relation can change the
/// existing ordinary-via choice. All other outcomes preserve the legacy
/// decision, including optional cutoff. The two raw candidates are supplied
/// by the existing caller; no additional candidate generator is invoked.
pub(super) fn verify_existing_arrival_preference(
    controller: &wow_navigation::MovementController,
    scope: CandidateScope,
    (ordinary, alternate): (&CheckedGroundHorizon, &CheckedGroundHorizon),
    legacy_preferred: bool,
    history: &Trail,
    risk: &GroundRouteRisk,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<VerifiedArrivalPreference> {
    let legacy_budget = super::route_budget(if legacy_preferred {
        alternate.full_hint_cost
    } else {
        ordinary.full_hint_cost
    });
    let mut ordinary =
        extend_existing_candidate(controller, scope, ordinary, history, risk, stop, false)?;
    let mut alternate =
        extend_existing_candidate(controller, scope, alternate, history, risk, stop, false)?;
    let mut ordinary_evidence = CandidateEvidence::observe(
        scope,
        CandidateSource::Ordinary,
        Some(&ordinary),
        false,
        history,
        risk,
    );
    let mut alternate_evidence = CandidateEvidence::observe(
        scope,
        CandidateSource::VisionVia,
        Some(&alternate),
        false,
        history,
        risk,
    );
    let stronger = |ordinary: &CandidateEvidence, alternate: &CandidateEvidence| {
        if [ordinary,alternate].iter().any(|e|matches!(e.observation.continuation,
            GroundObservedContinuation::KnownNegative(key)if key.kind==GroundKnownNegativeKind::LoadedSupportHole)){return None;}
        if compare(ordinary, alternate).reason
            == ComparisonReason::ChallengerArrivedBeyondKnownNegative
            && !alternate.reverses_checked_strip
        {
            Some(true)
        } else if compare(alternate, ordinary).reason
            == ComparisonReason::ChallengerArrivedBeyondKnownNegative
            && !ordinary.reverses_checked_strip
        {
            Some(false)
        } else {
            None
        }
    };
    let prefer_alternate = stronger(&ordinary_evidence, &alternate_evidence)?;
    let expected_ordinary = ordinary_evidence.observation.continuation;
    let expected_alternate = alternate_evidence.observation.continuation;
    if stop()
        || !controller.revalidate_candidate_continuation(
            scope.request,
            &mut ordinary,
            expected_ordinary,
            stop,
        )
        || !controller.revalidate_candidate_continuation(
            scope.request,
            &mut alternate,
            expected_alternate,
            stop,
        )
        || stop()
    {
        return None;
    }
    ordinary_evidence = CandidateEvidence::observe(
        scope,
        CandidateSource::Ordinary,
        Some(&ordinary),
        false,
        history,
        risk,
    );
    alternate_evidence = CandidateEvidence::observe(
        scope,
        CandidateSource::VisionVia,
        Some(&alternate),
        false,
        history,
        risk,
    );
    if stronger(&ordinary_evidence, &alternate_evidence) != Some(prefer_alternate)
        || !controller.candidate_continuation_assets_current(
            scope.request,
            &ordinary,
            expected_ordinary,
        )
        || !controller.candidate_continuation_assets_current(
            scope.request,
            &alternate,
            expected_alternate,
        )
    {
        return None;
    }
    let (proof, negative) = if prefer_alternate {
        (alternate, ordinary)
    } else {
        (ordinary, alternate)
    };
    // A preference may not enlarge the legacy candidate's initial operation
    // lifetime. The selected hint's own measured cost remains unmodified.
    if stop() || super::route_budget(proof.full_hint_cost) > legacy_budget {
        return None;
    }
    Some(VerifiedArrivalPreference {
        prefer_alternate,
        proof,
        negative,
        ordinary: ordinary_evidence,
        alternate: alternate_evidence,
    })
}

/// The physical evidence belongs to the generating path. A recovery
/// witness must never be attached to the retained ordinary horizon.
#[derive(Clone, Copy)]
pub(super) enum ObstructionSource<'a> {
    Retained(&'a CheckedGroundHorizon),
    Recovery(&'a CheckedGroundHorizon),
}

/// An opening is only a proposal. Both witness types require the same
/// independent later portal crossing and checked onward continuation.
#[cfg(test)]
pub(super) fn prove_directed_obstruction_rejoin(
    controller: &wow_navigation::MovementController,
    scope: CandidateScope,
    source: ObstructionSource<'_>,
    history: &Trail,
    risk: &GroundRouteRisk,
    openings: impl FnOnce(wow_navigation::GroundKnownNegativeKey, usize) -> Vec<wow_domain::Vec3>,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<(CheckedGroundHorizon, serde_json::Value)> {
    prove_directed_obstruction_rejoin_with_body(
        controller, scope, source, history, risk, openings, stop, false,
    )
}
#[derive(Clone, Copy, Debug, PartialEq)]
struct DirectedObstructionContact {
    occurrence: Option<usize>,
    point: wow_domain::Vec3,
    portal_normal: bool,
}

/// Preserve every original proposal and its order. New finite contacts get
/// one bounded opportunity between existing ones, never bypassing the first
/// ordinary proposal or duplicating an already offered exact contact.
fn interleave_separation_normals(
    remaining: &mut std::collections::VecDeque<DirectedObstructionContact>,
    normals: Vec<wow_domain::Vec3>,
    ordinary: &[wow_domain::Vec3],
) {
    let mut legacy = std::mem::take(remaining);
    let mut added = Vec::new();
    for point in normals {
        if ordinary.contains(&point) || added.contains(&point) {
            continue;
        }
        if added.len() >= ordinary.len() {
            break;
        }
        added.push(point);
        remaining.push_back(DirectedObstructionContact {
            occurrence: None,
            point,
            portal_normal: true,
        });
        if let Some(next) = legacy.pop_front() {
            remaining.push_back(next);
        }
    }
    remaining.append(&mut legacy);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn prove_directed_obstruction_rejoin_with_body(
    controller: &wow_navigation::MovementController,
    scope: CandidateScope,
    source: ObstructionSource<'_>,
    history: &Trail,
    risk: &GroundRouteRisk,
    openings: impl FnOnce(wow_navigation::GroundKnownNegativeKey, usize) -> Vec<wow_domain::Vec3>,
    stop: &(dyn Fn() -> bool + Sync),
    allow_body: bool,
) -> Option<(CheckedGroundHorizon, serde_json::Value)> {
    let (mut old, family) = match source {
        ObstructionSource::Retained(first) => (
            extend_existing_candidate(controller, scope, first, history, risk, stop, true)?,
            CandidateSource::Ordinary,
        ),
        ObstructionSource::Recovery(first) => (first.clone(), CandidateSource::RollingRecovery),
    };
    let witness = CandidateEvidence::observe(scope, family, Some(&old), false, history, risk);
    let known = witness.observation.continuation;
    let GroundObservedContinuation::KnownNegative(key) = known else {
        return None;
    };
    if matches!(source, ObstructionSource::Recovery(_))
        && key.kind != GroundKnownNegativeKind::SeparationOnly
    {
        return None;
    }
    if !witness.is_checked()
        || witness.reverses_checked_strip
        || !matches!(
            key.kind,
            GroundKnownNegativeKind::LoadedSupportHole | GroundKnownNegativeKind::SeparationOnly
        )
        || !controller.revalidate_candidate_continuation(scope.request, &mut old, known, stop)
    {
        return None;
    }
    let contacts: Vec<_> = match key.kind {
        GroundKnownNegativeKind::LoadedSupportHole => controller
            .directed_loaded_hole_portals(&old, scope.request, stop)?
            .into_iter()
            .map(|(index, pose)| DirectedObstructionContact {
                occurrence: Some(index),
                point: pose.point,
                portal_normal: false,
            })
            .collect(),
        GroundKnownNegativeKind::SeparationOnly => {
            openings(key, witness.observation.checked_strips)
                .into_iter()
                .map(|point| DirectedObstructionContact {
                    occurrence: None,
                    point,
                    portal_normal: false,
                })
                .collect()
        }
        _ => return None,
    };
    let ordinary_contacts = contacts.iter().map(|c| c.point).collect::<Vec<_>>();
    let mut contacts = std::collections::VecDeque::from(contacts);
    let mut body_attempted = false;
    let mut normals_attempted = false;
    while let Some(DirectedObstructionContact {
        occurrence,
        point: contact,
        portal_normal,
    }) = contacts.pop_front()
    {
        let reject = |stage: &str| {
            if occurrence.is_none() {
                tracing::trace!(?contact, stage, "separation opening rejected");
                #[cfg(test)]
                eprintln!(
                    "separation opening {contact:?} rejected {stage} cutoff={}",
                    stop()
                );
            }
        };
        if stop() {
            return None;
        }
        let Ok(raw) = controller.plan_ground_route_via(
            scope.request.current,
            contact,
            scope.request.destination,
            stop,
        ) else {
            reject("route");
            continue;
        };
        if !risk.allows_route(scope.request.current, raw.points()) || history.returns(raw.points())
        {
            reject("risk_or_history");
            continue;
        }
        let Some(first) =
            controller.checked_ground_horizon(&raw, scope.request, stop, |from, to| {
                risk.allows_step(from, to)
            })
        else {
            reject("first_strip");
            continue;
        };
        let Some(mut candidate) = extend_existing_candidate(
            controller,
            scope,
            &first,
            history,
            risk,
            stop,
            occurrence.is_none(),
        ) else {
            reject("extension");
            continue;
        };
        let evidence = CandidateEvidence::observe(
            scope,
            CandidateSource::VisionVia,
            Some(&candidate),
            false,
            history,
            risk,
        );
        if !portal_normal
            && !body_attempted
            && matches!(source, ObstructionSource::Retained(_))
            && key.kind == GroundKnownNegativeKind::SeparationOnly
            && evidence.is_checked()
            && !evidence.reverses_checked_strip
            && allow_body
            && let Some(blocker) = candidate.supported_prefix_blocker(scope.request)
        {
            body_attempted = true;
            if let Some(mut checked) = prove_localized_body_avoidance(
                controller, scope, &old, &candidate, blocker, history, risk, stop,
            ) && !stop()
                && controller.rebase_checked_ground_horizon(&mut checked, scope.request.current)
                && controller.candidate_continuation_assets_current(
                    scope.request,
                    &checked,
                    GroundObservedContinuation::PositiveTail,
                )
            {
                let summary = checked.localized_body_avoidance_summary()?;
                return Some((checked, summary));
            }
        }
        let expected = evidence.observation.continuation;
        // A completed currently checked ordinary failure of this exact
        // separation family can expose portal-side alternatives. Keep the
        // original body avoidance opportunity and every legacy candidate.
        // Unknown, interrupted, or unchecked evidence grants no new search.
        if !portal_normal
            && !body_attempted
            && !normals_attempted
            && matches!(source, ObstructionSource::Retained(_))
            && key.kind == GroundKnownNegativeKind::SeparationOnly
            && allow_body
            && evidence.is_checked()
            && !evidence.reverses_checked_strip
            && matches!(expected,GroundObservedContinuation::KnownNegative(k) if k.kind==GroundKnownNegativeKind::SeparationOnly)
            && controller.candidate_continuation_assets_current(scope.request, &candidate, expected)
            && !stop()
        {
            normals_attempted = true;
            if let Some(normals) =
                controller.separation_portal_normal_contacts(scope.request, &old, stop)
            {
                interleave_separation_normals(&mut contacts, normals, &ordinary_contacts);
            }
        }

        if !evidence.is_checked()
            || evidence.reverses_checked_strip
            || !matches!(
                expected,
                GroundObservedContinuation::PositiveTail | GroundObservedContinuation::Arrived
            )
            || !controller.rebase_checked_ground_horizon(&mut candidate, scope.request.current)
            || !controller.candidate_continuation_assets_current(
                scope.request,
                &candidate,
                expected,
            )
        {
            #[cfg(test)]
            if occurrence.is_none() {
                eprintln!(
                    "separation continuation strips={} expected={expected:?} reverse={} checked={}",
                    evidence.observation.checked_strips,
                    evidence.reverses_checked_strip,
                    evidence.is_checked()
                );
            }
            reject("continuation");
            continue;
        }
        let Some(relation) =
            controller.projected_suffix_rejoin(scope.request, &old, &candidate, stop)
        else {
            #[cfg(test)]
            eprintln!(
                "suffix strips={} graph={} raw_graph={} continuation={expected:?}",
                evidence.observation.checked_strips,
                candidate.segment.directed_corridor().is_some(),
                raw.directed_corridor().is_some()
            );
            reject("suffix");
            continue;
        };
        let current = CandidateEvidence::observe(
            scope,
            CandidateSource::VisionVia,
            Some(&candidate),
            false,
            history,
            risk,
        );
        if stop()
            || !current.is_checked()
            || current.reverses_checked_strip
            || !controller.candidate_continuation_assets_current(scope.request, &old, known)
            || !controller.candidate_continuation_assets_current(
                scope.request,
                &candidate,
                expected,
            )
        {
            reject("current");
            continue;
        }
        let summary = serde_json::json!({"portal_contact_occurrence":occurrence,"portal_normal_contact":portal_normal.then_some(contact),"source":format!("{family:?}"),"old":witness.summary(),"candidate":current.summary(),"relation":relation.summary()});
        candidate.mark_directed_rejoin(old, relation);
        return Some((candidate, summary));
    }
    None
}

/// One proof opportunity per exact physical crossing per round. Historical
/// positive first strips only order remaining optional proposals; no group is
/// removed, and stable ties preserve the original crossing order.
fn body_avoidance_proof_round<T>(
    groups: &[std::vec::IntoIter<T>],
    current_first_positive: impl Fn(usize) -> bool,
    stopped: impl Fn() -> bool,
) -> Option<Vec<usize>> {
    if stopped() {
        return None;
    }
    let (mut positive, other): (Vec<_>, Vec<_>) = (0..groups.len())
        .filter(|&i| !groups[i].as_slice().is_empty())
        .partition(|&i| current_first_positive(i));
    positive.extend(other);
    (!stopped()).then_some(positive)
}

/// Proof order only. Give one sibling of a freshly evidenced crossing
/// a chance before spending the remaining budget on unrelated crossings.
fn schedule_first_positive_sibling(
    order: &mut std::collections::VecDeque<usize>,
    group: usize,
    first_positive: bool,
    has_sibling: bool,
    stopped: bool,
) {
    if first_positive && has_sibling && !stopped && !order.is_empty() {
        order.push_front(group);
    }
}

/// Bounded local body detour using the current original finite portal.
/// Crossing proposals and post-cross continuation are separate phases;
/// neither a projected contact nor a raw graph grants actor authority.
#[allow(clippy::too_many_arguments)]
fn prove_localized_body_avoidance(
    controller: &wow_navigation::MovementController,
    scope: CandidateScope,
    old: &CheckedGroundHorizon,
    body: &CheckedGroundHorizon,
    blocker: &wow_navigation::SupportedPrefixBlocker,
    history: &Trail,
    risk: &GroundRouteRisk,
    outer_stop: &(dyn Fn() -> bool + Sync),
) -> Option<CheckedGroundHorizon> {
    use std::collections::HashSet;
    use wow_domain::{Vec3, WorldPosition};
    let stopped = outer_stop;
    let generation_stopped = outer_stop;
    let body_observed =
        GroundCandidateObservation::from_checked(scope.request, Some(body), None, false);
    if generation_stopped() || !(1..=2).contains(&body_observed.checked_strips) {
        return None;
    }
    let guide =
        controller.supported_prefix_body_guide(scope.request, old, blocker, &generation_stopped);

    let guide = guide?;
    let mut projected = history.clone();
    let mut here = scope.request.current;
    let mut leg = body;
    for i in 0..body_observed.checked_strips {
        if generation_stopped()
            || !leg.captured_assets_current()
            || !risk.allows_route(here, leg.segment.points())
            || projected.returns_checked_horizon(leg.segment.points())
        {
            return None;
        }
        projected = projected.projected_exact_suffix(
            leg.segment.points(),
            here.point,
            leg.endpoint.point,
        )?;
        here = leg.endpoint;
        if i + 1 < body_observed.checked_strips {
            leg = leg.prepared.as_deref()?;
        }
    }
    if here != guide.origin() {
        return None;
    }
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    enum Phase {
        Approach,
        Crossed,
        Onward,
    }
    #[derive(Clone)]
    struct Node {
        pose: WorldPosition,
        trail: Trail,
        contacts: Vec<wow_navigation::BodyAvoidanceContact>,
        arc: f32,
        assets: Option<wow_navigation::VisionAssetEvidence>,
        phase: Phase,
        target: usize,
    }
    let portals = guide.portal_contacts();
    let mut queue = (0..portals.len())
        .map(|target| Node {
            pose: here,
            trail: projected.clone(),
            contacts: Vec::new(),
            arc: 0.,
            assets: None,
            phase: Phase::Approach,
            target,
        })
        .collect::<Vec<_>>();
    let mut round = 0;
    let mut visited = HashSet::new();
    // Independent complete-geometry proposals from distinct physical
    // crossings, not three near-identical continuations of one contact.
    let mut groups: Vec<([Vec3; 2], Vec<Node>)> = Vec::new();
    let mut expanded = 0usize;
    // Same finite ahead connector profile; cancellation and the explicit
    // 160-node bound limit proposal generation, not elapsed time.
    while !queue.is_empty() && !generation_stopped() && groups.len() < 3 && expanded < 160 {
        let crossed = queue.iter().any(|n| n.phase == Phase::Crossed);
        let score = |n: &Node| {
            let target = if crossed {
                guide.onward_contact().point
            } else {
                portals[n.target][1].point
            };
            n.pose.point.distance(target) + 0.015 * n.contacts.len() as f32
        };
        let mut chosen = None;
        for _ in 0..portals.len() {
            let t = round % portals.len();
            round += 1;
            if let Some((i, _)) = queue
                .iter()
                .enumerate()
                .filter(|(_, n)| {
                    n.target == t
                        && n.phase
                            == if crossed {
                                Phase::Crossed
                            } else {
                                Phase::Approach
                            }
                })
                .min_by(|(_, a), (_, b)| score(a).total_cmp(&score(b)))
            {
                chosen = Some(i);
                break;
            }
        }
        let Some(i) = chosen else { break };
        let node = queue.swap_remove(i);
        expanded += 1;
        let crossing = if node.phase == Phase::Crossed {
            let from = node
                .contacts
                .iter()
                .rev()
                .nth(1)
                .map_or(here.point, |c| c.endpoint.point);
            let pair = [from, node.pose.point];
            if groups.iter().any(|(p, _)| *p == pair) {
                continue;
            }
            Some(pair)
        } else {
            None
        };
        let mut ready = Vec::new();
        let target = if crossed {
            guide.onward_contact().point
        } else {
            portals[node.target][1].point
        };
        let portal = portals[node.target][1].point;
        let blocked = guide.blocker_direction();
        let side = ((blocked.x - here.point.x) * (portal.y - here.point.y)
            - (blocked.y - here.point.y) * (portal.x - here.point.x))
            .signum();
        let side = if side == 0. { 1. } else { side };
        let base = (target.y - node.pose.point.y).atan2(target.x - node.pose.point.x);
        let maximum = scope.request.maximum_step.min(0.7);
        let source = node.contacts.last().map_or(guide.owner(), |c| c.surface);
        for cap in [maximum, maximum * 0.5] {
            for k in [0, 2, -2, 4, -4, 6, -6, 8, 1, -1, 3, -3, 5, -5, 7, -7] {
                if generation_stopped() || ready.len() >= 3 {
                    break;
                }
                let heading = base + side * k as f32 * std::f32::consts::TAU / 16.;
                let target = Vec3::new(
                    node.pose.point.x + heading.cos() * cap,
                    node.pose.point.y + heading.sin() * cap,
                    node.pose.point.z,
                );
                let Some(contact) = controller.supported_prefix_body_contact(
                    &guide,
                    node.pose,
                    source,
                    target,
                    cap,
                    &generation_stopped,
                ) else {
                    continue;
                };
                let next = contact.endpoint;
                let points = [node.pose.point, next.point];
                if !risk.allows_step(node.pose, next.point)
                    || node.trail.returns_checked_horizon(&points)
                    || node.trail.reverses_recent_departure(&points)
                {
                    continue;
                }
                let Some(trail) =
                    node.trail
                        .projected_exact_suffix(&points, node.pose.point, next.point)
                else {
                    continue;
                };
                let mut child = node.clone();
                child.pose = next;
                child.trail = trail;
                child.arc += node.pose.point.distance(next.point);
                if child.arc > 10. || !child.arc.is_finite() {
                    continue;
                }
                if node.phase == Phase::Approach && contact.crossed == Some(guide.occurrence()) {
                    child.phase = Phase::Crossed;
                } else if node.phase == Phase::Crossed {
                    child.phase = Phase::Onward;
                }
                // Cumulative current static proof, not a snapped search pose.
                if !contact.assets().current() {
                    continue;
                }
                if let Some(assets) = child.assets.as_mut() {
                    if !assets.include_current_survey(contact.assets()) {
                        continue;
                    }
                } else {
                    child.assets = Some(contact.assets().clone());
                }
                child.contacts.push(contact);
                let p = next.point;
                let key = (
                    (p.x * 5.).round() as i32,
                    (p.y * 5.).round() as i32,
                    (p.z * 5.).round() as i32,
                    (next.orientation * 4.).round() as i32,
                    child.phase,
                    child.target,
                );
                if !visited.insert(key) {
                    continue;
                }
                if child.phase == Phase::Onward {
                    ready.push(child);
                } else {
                    queue.push(child);
                }
            }
        }
        if let Some(crossing) = crossing
            && !ready.is_empty()
        {
            groups.push((crossing, ready));
        }
    }

    // Start with independent crossings in original order. One freshly
    // evidenced crossing may promote its next sibling. Later rounds schedule a
    // group with an already checked current first onward strip sooner. That
    // evidence is only a hint for which optional proof to try next: it is not
    // a negative memo, a successful continuation, or movement permission.
    let mut groups = groups
        .into_iter()
        .map(|(_, nodes)| nodes.into_iter())
        .collect::<Vec<_>>();
    let mut first_positive: Vec<
        Option<(wow_navigation::VisionAssetEvidence, CheckedGroundHorizon)>,
    > = vec![None; groups.len()];
    loop {
        let order = body_avoidance_proof_round(
            &groups,
            |i| {
                first_positive[i].as_ref().is_some_and(|(local, first)| {
                    local.current() && first.captured_assets_current()
                })
            },
            stopped,
        )?;
        if order.is_empty() {
            break;
        }
        let mut order = std::collections::VecDeque::from(order);
        while let Some(group) = order.pop_front() {
            let Some(node) = groups[group].next() else {
                continue;
            };
            if stopped() {
                return None;
            }
            let strip = controller.checked_supported_prefix_body_strip(
                &guide,
                &node.contacts,
                &stopped,
                |a, b| risk.allows_step(a, b),
            );

            let Some(strip) = strip else {
                continue;
            };
            let local_scope = CandidateScope {
                request: GroundStaticJoinRequest {
                    current: here,
                    ..scope.request
                },
                ..scope
            };
            let evidence = CandidateEvidence::observe(
                local_scope,
                CandidateSource::LocalAlternate,
                Some(&strip.horizon),
                false,
                &projected,
                risk,
            );

            if !evidence.is_checked() || evidence.reverses_checked_strip {
                continue;
            }
            let Some(after) = projected.projected_exact_suffix(
                strip.horizon.segment.points(),
                here.point,
                strip.horizon.endpoint.point,
            ) else {
                continue;
            };
            let onward_scope = CandidateScope {
                request: GroundStaticJoinRequest {
                    current: strip.horizon.endpoint,
                    ..scope.request
                },
                ..scope
            };
            let Some(raw) = controller
                .plan_route_cancellable(
                    onward_scope.request.current,
                    scope.request.destination,
                    &stopped,
                )
                .ok()
            else {
                continue;
            };
            let Some(first) =
                controller.checked_ground_horizon(&raw, onward_scope.request, &stopped, |a, b| {
                    risk.allows_step(a, b)
                })
            else {
                continue;
            };
            let current_first_positive = CandidateEvidence::observe(
                onward_scope,
                CandidateSource::Ordinary,
                Some(&first),
                false,
                &after,
                risk,
            )
            .admits_ordinary_incumbent();
            let onward = extend_existing_candidate(
                controller,
                onward_scope,
                &first,
                &after,
                risk,
                &stopped,
                true,
            );
            if current_first_positive && strip.assets().current() && first.captured_assets_current()
            {
                schedule_first_positive_sibling(
                    &mut order,
                    group,
                    first_positive[group].is_none(),
                    !groups[group].as_slice().is_empty(),
                    stopped(),
                );
                first_positive[group] = Some((strip.assets().clone(), first));
            }
            let Some(onward) = onward else {
                continue;
            };

            if !CandidateEvidence::observe(
                onward_scope,
                CandidateSource::Ordinary,
                Some(&onward),
                false,
                &after,
                risk,
            )
            .admits_directed_rejoin()
            {
                continue;
            }
            fn append(base: &mut CheckedGroundHorizon, next: CheckedGroundHorizon) {
                let mut last = base;
                while let Some(ref mut tail) = last.prepared {
                    last = tail;
                }
                last.prepared = Some(Box::new(next));
            }
            fn cap(base: &mut CheckedGroundHorizon, remaining: usize) {
                if remaining <= 1 {
                    base.prepared = None;
                } else if let Some(next) = base.prepared.as_deref_mut() {
                    cap(next, remaining - 1);
                }
            }
            let mut candidate = body.clone();
            let mut local = strip.horizon.clone();
            append(&mut local, onward.clone());
            append(&mut candidate, local);
            cap(&mut candidate, 4);
            if !CandidateEvidence::observe(
                scope,
                CandidateSource::VisionVia,
                Some(&candidate),
                false,
                history,
                risk,
            )
            .admits_directed_rejoin()
                || !controller.bind_localized_body_avoidance(
                    &mut candidate,
                    &guide,
                    &strip,
                    old,
                    &onward,
                    &stopped,
                )
                || stopped()
            {
                continue;
            }
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn far_continuation_requires_distinct_checked_contact_and_onward_leg() {
        use wow_domain::Vec3;
        use wow_navigation::detour::SurfaceIdentity;
        let floor = |polygon| SurfaceIdentity {
            map_id: 1,
            tile: [0, 0, 0],
            polygon,
        };
        let a = floor(1);
        let b = floor(2);
        let p = |x, y, surface| (Vec3::new(x, y, 0.), Some(surface));
        // Same ordered portal, physically different crossing contacts.
        let old = [p(0., 0., a), p(1., 0., a), p(2., 0., b), p(3., 0., b)];
        let new = [p(0., 0., a), p(1., 2., a), p(2., 2., b), p(3., 2., b)];
        assert!(super::reached_distinct_contact(
            &old,
            &new,
            Vec3::new(2., 2., 0.),
            b,
            0.7
        ));
        assert!(!super::reached_distinct_contact(
            &old,
            &new,
            Vec3::new(2., 2., 0.),
            a,
            0.7
        ));
        assert!(!super::reached_distinct_contact(
            &old,
            &new[..3],
            Vec3::new(2., 2., 0.),
            b,
            0.7
        ));
        // Different raw via metadata cannot make the same physical contact a
        // new branch or suppress another crossing of that portal.
        let alias = [p(0., 0., a), p(1., 0.1, a), p(2., 0.1, b), p(3., 0., b)];
        assert!(!super::reached_distinct_contact(
            &old,
            &alias,
            Vec3::new(2., 0.1, 0.),
            b,
            0.7
        ));
        // Mirrored crossing must be treated just like the first one.
        let other = [p(0., 0., a), p(1., -2., a), p(2., -2., b), p(3., -2., b)];
        assert!(super::reached_distinct_contact(
            &old,
            &other,
            Vec3::new(2., -2., 0.),
            b,
            0.7
        ));
    }

    #[test]
    fn normal_separation_contacts_interleave_without_losing_legacy_or_duplicates() {
        use wow_domain::Vec3;
        let p = |x| Vec3::new(x, 0., 0.);
        let ordinary = [p(1.), p(2.), p(3.)];
        let mut queue =
            std::collections::VecDeque::from([2., 3.].map(|x| DirectedObstructionContact {
                occurrence: None,
                point: p(x),
                portal_normal: false,
            }));
        interleave_separation_normals(
            &mut queue,
            vec![p(1.), p(4.), p(4.), p(5.), p(2.), p(6.), p(7.)],
            &ordinary,
        );
        assert_eq!(
            queue
                .into_iter()
                .map(|c| (c.point, c.portal_normal))
                .collect::<Vec<_>>(),
            [
                (p(4.), true),
                (p(2.), false),
                (p(5.), true),
                (p(3.), false),
                (p(6.), true)
            ]
        );
    }

    #[test]
    fn fresh_checked_crossing_can_prove_one_sibling_before_unrelated_work() {
        use std::collections::VecDeque;
        let mut order = VecDeque::from([2, 3]);
        schedule_first_positive_sibling(&mut order, 1, false, true, false);
        schedule_first_positive_sibling(&mut order, 1, true, false, false);
        schedule_first_positive_sibling(&mut order, 1, true, true, true);
        assert_eq!(order, [2, 3]);
        schedule_first_positive_sibling(&mut order, 1, true, true, false);
        assert_eq!(order.pop_front(), Some(1));
        // A second positive is not a new crossing and cannot starve others.
        schedule_first_positive_sibling(&mut order, 1, false, true, false);
        assert_eq!(order, [2, 3]);
        order.clear();
        schedule_first_positive_sibling(&mut order, 1, true, true, false);
        assert!(order.is_empty());
    }

    #[test]
    fn body_crossing_round_prefers_positive_first_without_starving_other_groups() {
        let mut groups = vec![
            vec![0, 1, 2].into_iter(),
            vec![3, 4].into_iter(),
            vec![5, 6].into_iter(),
        ];
        assert_eq!(
            body_avoidance_proof_round(&groups, |_| false, || false),
            Some(vec![0, 1, 2])
        );
        for group in &mut groups {
            group.next();
        }
        assert_eq!(
            body_avoidance_proof_round(&groups, |i| i == 1 || i == 2, || false),
            Some(vec![1, 2, 0])
        );
        // Stale positive evidence or no positive first restores stable order.
        assert_eq!(
            body_avoidance_proof_round(&groups, |_| false, || false),
            Some(vec![0, 1, 2])
        );
        // An expired worker may not inspect new preference evidence.
        assert_eq!(
            body_avoidance_proof_round(&groups, |_| panic!("expired"), || true),
            None
        );
        let stopped = std::cell::Cell::new(false);
        assert_eq!(
            body_avoidance_proof_round(
                &groups,
                |_| {
                    stopped.set(true);
                    true
                },
                || stopped.get()
            ),
            None
        );
        for group in &mut groups {
            group.next();
        }
        assert_eq!(
            body_avoidance_proof_round(&groups, |_| true, || false),
            Some(vec![0])
        );
        groups[0].next();
        assert_eq!(
            body_avoidance_proof_round(&groups, |_| true, || false),
            Some(vec![])
        );
    }

    use super::*;
    use wow_domain::{ValidityStamp, Vec3, WorldPosition};
    use wow_navigation::{
        GroundContinuationUnknown, GroundKnownNegativeKey, GroundKnownNegativeKind,
        GroundPreviewContext,
    };

    fn scope() -> CandidateScope {
        CandidateScope {
            request: GroundStaticJoinRequest {
                context: GroundPreviewContext {
                    stamp: ValidityStamp::default(),
                    character: 1,
                },
                current: WorldPosition {
                    map: 0,
                    point: Vec3::new(1., 2., 3.),
                    orientation: 0.,
                },
                destination: Vec3::new(8., 9., 3.),
                maximum_step: 0.7,
                acceptable_range: 0.6,
                use_3d_arrival: true,
            },
            movement: 11,
            work: 22,
            installed_revision: Some(33),
        }
    }

    fn candidate(
        source: CandidateSource,
        identity: u64,
        outcome: GroundObservedContinuation,
    ) -> CandidateEvidence {
        CandidateEvidence {
            scope: scope(),
            source,
            identity,
            observation: GroundCandidateObservation {
                checked_strips: 1,
                endpoint: Some(scope().request.current),
                continuation: outcome,
                asset_current_at_comparison:
                    wow_navigation::GroundCandidateAssetObservation::CapturedAtProofNotRevalidated,
            },
            admissibility: CandidateAdmissibility::Checked,
            reverses_checked_strip: false,
            provenance: CapturedProvenance::Unmapped,
            projected_history_available: true,
        }
    }

    fn known() -> GroundObservedContinuation {
        GroundObservedContinuation::KnownNegative(GroundKnownNegativeKey {
            kind: GroundKnownNegativeKind::StaticBlocked,
            from: scope().request.current,
            to: Vec3::new(1.5, 2., 3.),
        })
    }

    #[test]
    fn progress_connector_preserves_unknown_and_positive_but_rejects_typed_negative() {
        for outcome in [
            GroundObservedContinuation::Arrived,
            GroundObservedContinuation::PositiveTail,
            GroundObservedContinuation::Unknown(GroundContinuationUnknown::NotExamined),
            GroundObservedContinuation::Unknown(GroundContinuationUnknown::Incomplete),
        ] {
            assert!(progress_connector_without_negative(outcome));
        }
        let GroundObservedContinuation::KnownNegative(base) = known() else {
            panic!()
        };
        for kind in [
            GroundKnownNegativeKind::StaticBlocked,
            GroundKnownNegativeKind::SeparationOnly,
            GroundKnownNegativeKind::LoadedSupportHole,
        ] {
            assert!(!progress_connector_without_negative(
                GroundObservedContinuation::KnownNegative(GroundKnownNegativeKey { kind, ..base })
            ));
        }
        assert!(!progress_connector_without_negative(
            GroundObservedContinuation::Cancelled
        ));
        assert!(!progress_connector_without_negative(
            GroundObservedContinuation::Unknown(GroundContinuationUnknown::ScopeMismatch)
        ));
    }

    #[test]
    #[ignore = "requires WOW_TEST_DATA maps, MMAP and VMAP"]
    fn recorded_recovery_rejects_turn_inside_prepared_successor() {
        let controller = recorded_asset_controller();
        let mut scope = scope();
        let origin = WorldPosition {
            map: 0,
            point: Vec3::new(-5641.0176, -418.57056, 376.58548),
            orientation: -1.3428693,
        };
        let request = GroundStaticJoinRequest {
            current: origin,
            destination: Vec3::new(-5590.81, -523.344, 399.735),
            maximum_step: 0.7,
            acceptable_range: 3.75,
            use_3d_arrival: true,
            ..scope.request
        };
        scope.request = request;
        let mut history = Trail::default();
        history.observe(Vec3::new(-5641.367, -418.56494, 376.21667));
        history.observe(origin.point);
        let risk = GroundRouteRisk::default();
        let mut seen = false;
        let found = controller.local_ground_alternate(request, &|| false, |plan| {
            let Some(mut proof) =
                controller.checked_ground_horizon(plan, request, &|| false, |a, b| {
                    risk.allows_step(a, b)
                })
            else {
                return false;
            };
            if !controller.prepare_ground_continuation(&mut proof, request, &|| false, |a, b| {
                risk.allows_step(a, b)
            }) {
                return false;
            }
            let evidence = CandidateEvidence::observe(
                scope,
                CandidateSource::RollingRecovery,
                Some(&proof),
                false,
                &history,
                &risk,
            );
            let accepted = evidence.admits_ordinary_incumbent();
            if let Some(second) = proof.prepared.as_ref()
                && second.segment.points().windows(3).any(|p| {
                    p[1].distance(Vec3::new(-5644.7563, -429.06827, 377.28537)) < 0.01
                        && wow_navigation::route_reverses_heading(
                            &p[1..],
                            (p[1].x - p[0].x, p[1].y - p[0].y),
                        )
                })
            {
                assert!(!history.reverses_handoff(proof.segment.points()));
                assert!(evidence.reverses_checked_strip && !accepted);
                seen = true;
            }
            accepted
        });
        assert!(seen && found.is_some());
    }

    #[test]
    #[ignore = "requires deployed WOW_TEST_DATA maps, MMAP and VMAP"]
    fn recorded_separation_resurvey_retains_checked_lateral_exit() {
        let controller = recorded_asset_controller();
        let seam = WorldPosition {
            map: 0,
            point: Vec3::new(-6_095.512_7, 49.473_278, 413.712_55),
            orientation: -1.004_134_5,
        };
        let key = GroundKnownNegativeKey {
            kind: GroundKnownNegativeKind::SeparationOnly,
            from: WorldPosition {
                point: Vec3::new(-6_088.816_4, 48.259_16, 412.893_83),
                ..seam
            },
            to: Vec3::new(-6_088.229, 48.152_687, 412.607_42),
        };
        let (openings, fresh) = controller.separation_openings(key, seam, seam, None, &|| false);
        eprintln!("OPENINGS {openings:?}");
        assert!(fresh && openings.len() <= 4);
        assert!(
            openings
                .iter()
                .any(|p| (p.x + 6_093.488).hypot(p.y - 43.825_283) < 0.01)
        );
        assert!(
            controller
                .separation_openings(key, seam, seam, None, &|| true)
                .0
                .is_empty()
        );
        assert!(
            controller
                .separation_openings(key, seam, WorldPosition { map: 1, ..seam }, None, &|| false)
                .0
                .is_empty()
        );
        assert!(
            controller
                .separation_openings(
                    GroundKnownNegativeKey {
                        kind: GroundKnownNegativeKind::StaticBlocked,
                        ..key
                    },
                    seam,
                    seam,
                    None,
                    &|| false
                )
                .0
                .is_empty()
        );
    }

    fn recorded_asset_controller() -> wow_navigation::MovementController {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        wow_navigation::MovementController::new_with_mmaps_and_vmaps(
            wow_navigation::TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap()
        .with_maximum_step(0.7)
    }

    #[test]
    #[ignore = "requires deployed WOW_TEST_DATA maps, MMAP and VMAP"]
    fn recorded_progress_connector_requires_distinct_onward_from_separation_only() {
        let controller = recorded_asset_controller();
        // Coldridge 2160, archived combined trace sequence 721. Reconstruct
        // the same generated ordinary progress connector with the real assets.
        let origin = WorldPosition {
            map: 0,
            point: Vec3::new(-6068.7944, 44.66323, 409.68066),
            orientation: -0.24110784,
        };
        let request = GroundStaticJoinRequest {
            current: origin,
            destination: Vec3::new(-5590.81, -523.344, 399.735),
            acceptable_range: 3.75,
            use_3d_arrival: true,
            maximum_step: 0.7,
            ..scope().request
        };
        let scope = CandidateScope { request, ..scope() };
        let risk = GroundRouteRisk::default();
        let mut trail = Trail::default();
        trail.observe(Vec3::new(-6069.4536, 44.825317, 409.52814));
        trail.observe(origin.point);
        let chosen = controller
            .plan_progress_connector_with_history(
                request,
                &|| false,
                |_, _| true,
                |plan| {
                    plan.points().len() == 15
                        && plan.points().last().is_some_and(|p| {
                            p.distance(Vec3::new(-6_063.676, 38.580376, 407.69217)) < 0.02
                        })
                },
                |_| false,
            )
            .expect("the archived connector is still generated");
        let proof = controller
            .checked_ground_horizon(&chosen, request, &|| false, |from, to| {
                risk.allows_step(from, to)
            })
            .expect("recorded safe first strip");
        let before = GroundCandidateObservation::from_checked(request, Some(&proof), None, false);
        let GroundObservedContinuation::KnownNegative(key) = before.continuation else {
            panic!("expected recorded negative continuation, got {before:?}");
        };
        assert_eq!(key.kind, GroundKnownNegativeKind::SeparationOnly);
        assert_eq!(before.checked_strips, 1);
        assert!(
            key.from
                .point
                .distance(Vec3::new(-6067.8013, 43.482582, 408.71158))
                < 0.02
        );
        assert!(controller.candidate_continuation_assets_current(
            request,
            &proof,
            before.continuation
        ));
        // A positive checked first strip cannot reacquire the route through
        // repeated admission without changed onward evidence.
        for _ in 0..2 {
            let mut attempted = proof.clone();
            assert!(!admit_progress_connector_onward(
                &controller,
                scope,
                &mut attempted,
                &trail,
                &risk,
                true,
                &|| false,
            ));
            assert_eq!(
                GroundCandidateObservation::from_checked(request, Some(&attempted), None, false),
                before,
            );
        }
    }

    #[test]
    #[ignore = "requires deployed WOW_TEST_DATA maps, MMAP and VMAP"]
    fn recorded_reachable_seam_selects_a_strictly_clear_distinct_step_after_replanning() {
        let controller = recorded_asset_controller();
        // Coldridge 2160, fixed-budget move 376. Reconstruct
        // the same generated ordinary progress connector with the real assets.
        let origin = WorldPosition {
            map: 0,
            point: Vec3::new(-6068.36, 44.619324, 409.8183),
            orientation: -0.076818235,
        };
        let request = GroundStaticJoinRequest {
            current: origin,
            destination: Vec3::new(-5590.81, -523.344, 399.735),
            acceptable_range: 3.75,
            use_3d_arrival: true,
            maximum_step: 0.7,
            ..scope().request
        };
        let scope = CandidateScope { request, ..scope() };
        let risk = GroundRouteRisk::default();
        let mut trail = Trail::default();
        trail.observe(Vec3::new(-6068.7627, 44.65033, 409.68497));
        trail.observe(origin.point);
        let chosen = controller
            .plan_progress_connector_with_history(
                request,
                &|| false,
                |_, _| true,
                |plan| {
                    plan.points().len() == 16
                        && plan.points().last().is_some_and(|p| {
                            p.distance(Vec3::new(-6063.2114, 38.49613, 407.6536)) < 0.02
                        })
                },
                |_| false,
            )
            .expect("the archived connector is still generated");
        let proof = controller
            .checked_ground_horizon(&chosen, request, &|| false, |from, to| {
                risk.allows_step(from, to)
            })
            .expect("recorded safe first strip");
        let before = GroundCandidateObservation::from_checked(request, Some(&proof), None, false);
        let GroundObservedContinuation::KnownNegative(key) = before.continuation else {
            panic!("expected recorded negative continuation, got {before:?}");
        };
        assert_eq!(key.kind, GroundKnownNegativeKind::SeparationOnly);
        assert_eq!(before.checked_strips, 1);
        assert!(
            key.from
                .point
                .distance(Vec3::new(-6067.619, 43.738983, 409.01294))
                < 0.02
        );
        assert!(controller.candidate_continuation_assets_current(
            request,
            &proof,
            before.continuation
        ));
        // Resubmit the same raw connector under two distinct planning jobs.
        // Neither job may dispatch the known separation-only edge.
        for attempt in 0..2 {
            let scope = CandidateScope {
                work: scope.work + attempt,
                installed_revision: controller.installed_route_revision(),
                ..scope
            };
            let mut attempted = controller
                .checked_ground_horizon(&chosen, request, &|| false, |a, b| risk.allows_step(a, b))
                .unwrap();
            assert_eq!(
                GroundCandidateObservation::from_checked(request, Some(&attempted), None, false)
                    .continuation,
                GroundObservedContinuation::KnownNegative(key)
            );
            assert!(admit_progress_connector_onward(
                &controller,
                scope,
                &mut attempted,
                &trail,
                &risk,
                true,
                &|| false
            ));
            let next = attempted
                .prepared
                .as_deref_mut()
                .expect("independent departure");
            assert_eq!(next.segment.points()[0], key.from.point);
            assert_ne!(next.segment.points()[1], key.to);
            assert!(controller.rebase_checked_ground_horizon(next, key.from));
            assert!(next.captured_assets_current());
            controller.install_checked_horizon_route(next.segment.clone(), key.from.point);
            let step = controller
                .next_step_with_3d_arrival(
                    key.from,
                    request.destination,
                    request.acceptable_range,
                    wow_navigation::LocomotionMode::Ground,
                    request.use_3d_arrival,
                )
                .unwrap()
                .unwrap();
            assert!(controller.strictly_clear_ground_step(key.from, step.next));
            assert_ne!(step.next, key.to);
            assert_ne!(step.next, key.from.point);
        }
        let mut cancelled = proof.clone();
        assert!(!admit_progress_connector_onward(
            &controller,
            scope,
            &mut cancelled,
            &trail,
            &risk,
            true,
            &|| true
        ));
        assert!(cancelled.prepared.is_none());
    }

    #[test]
    #[ignore = "requires deployed WOW_TEST_DATA maps, MMAP and VMAP"]
    fn recorded_prepared_vision_still_compares_a_current_static_obstruction() {
        let c = recorded_asset_controller();
        let start = WorldPosition {
            map: 0,
            point: Vec3::new(-6_160.491_7, 118.373_9, 421.662_6),
            orientation: -1.004,
        };
        let request = GroundStaticJoinRequest {
            current: start,
            destination: Vec3::new(-5_590.81, -523.344, 399.735),
            acceptable_range: 3.75,
            ..scope().request
        };
        let scope = CandidateScope { request, ..scope() };
        let mut trail = Trail::default();
        trail.observe(Vec3::new(-6_160.585, 118.520_48, 421.681_46));
        trail.observe(start.point);
        let risk = GroundRouteRisk::default();
        let stop = || false;
        let checked = |p: &wow_navigation::PlannedRoute| {
            c.checked_ground_horizon(p, request, &stop, |a, b| risk.allows_step(a, b))
        };
        let ordinary = c
            .plan_route_cancellable(start, request.destination, &stop)
            .unwrap();
        let blocked = c
            .preview_ground_bypass_candidate(&ordinary, request, false, &stop)
            .1
            .unwrap();
        // Competing ordinary opening at the same physical pose after 116 dispatched moves.
        let vision = c
            .plan_ground_route_via(
                start,
                Vec3::new(-6_148.503, 118.890_495, 422.589_17),
                request.destination,
                &stop,
            )
            .unwrap();
        let bypass = c
            .plan_local_bypass_admitted(
                &blocked,
                &stop,
                |a, b| risk.allows_step(a, b),
                |p| risk.allows_route(start, p.points()),
                |p| checked(p).is_some(),
            )
            .unwrap()
            .unwrap()
            .plan;
        let vision = checked(&vision).unwrap();
        let bypass = checked(&bypass).unwrap();
        let mut vision = vision;
        assert!(
            c.prepare_ground_continuation(&mut vision, request, &stop, |a, b| risk
                .allows_step(a, b))
        );
        let e = CandidateEvidence::observe(
            scope,
            CandidateSource::VisionVia,
            Some(&vision),
            false,
            &trail,
            &risk,
        );
        assert!(e.admits_directed_rejoin());
        assert!(!e.has_unverified_vision_tail());
        assert!(!better_onward(&c, request, &vision, &bypass, &stop));
        let bypass = verified_onward(&c, scope, &bypass, &trail, &risk, true, &stop).unwrap();
        assert!(better_onward(&c, request, &vision, &bypass, &stop));
        assert!(!better_onward(&c, request, &bypass, &vision, &stop));
        assert!(!better_onward(&c, request, &vision, &vision, &stop));
        assert!(!better_onward(&c, request, &vision, &bypass, &|| true));
        let wrong = GroundStaticJoinRequest {
            current: WorldPosition { map: 1, ..start },
            ..request
        };
        assert!(!better_onward(&c, wrong, &vision, &bypass, &stop));
        c.install_checked_horizon_route(bypass.segment.clone(), start.point);
        let step = c
            .next_step_with_3d_arrival(
                start,
                request.destination,
                request.acceptable_range,
                wow_navigation::LocomotionMode::Ground,
                request.use_3d_arrival,
            )
            .unwrap()
            .unwrap();
        assert!(c.strictly_clear_ground_step(start, step.next));
        assert!(trail.allows_replacement_step(start.point, step.next));
    }

    #[test]
    #[ignore = "requires deployed WOW_TEST_DATA maps, MMAP and VMAP"]
    fn recorded_durnan_uses_checked_onward_cost_not_the_first_vision_strip() {
        let c = recorded_asset_controller();
        let start = WorldPosition {
            map: 0,
            point: Vec3::new(-6_137.428, 385.7798, 395.5425),
            orientation: 0.,
        };
        let request = GroundStaticJoinRequest {
            current: start,
            destination: Vec3::new(-6_058.379, 385.14322, 393.05124),
            ..scope().request
        };
        let scope = CandidateScope { request, ..scope() };
        let mut trail = Trail::default();
        trail.observe(Vec3::new(-6_138.407_7, 385.75897, 395.54248));
        trail.observe(Vec3::new(-6_137.708, 385.77383, 395.5425));
        trail.observe(start.point);
        let risk = GroundRouteRisk::default();
        let stop = || false;
        let checked = |p: &wow_navigation::PlannedRoute| {
            c.checked_ground_horizon(p, request, &stop, |a, b| risk.allows_step(a, b))
        };
        let ordinary = c
            .plan_route_cancellable(start, request.destination, &stop)
            .unwrap();
        let blocked = c
            .preview_ground_bypass_candidate(&ordinary, request, false, &stop)
            .1
            .unwrap();
        // The normal corrected vision worker proposed this opening at road move 93.
        let vision = c
            .plan_ground_route_via(
                start,
                Vec3::new(-6_127.58, 384.0433, 395.54333),
                request.destination,
                &stop,
            )
            .unwrap();
        let bypass = c
            .plan_local_bypass_admitted(
                &blocked,
                &stop,
                |a, b| risk.allows_step(a, b),
                |p| risk.allows_route(start, p.points()),
                |p| checked(p).is_some(),
            )
            .unwrap()
            .unwrap()
            .plan;
        let vision = checked(&vision).unwrap();
        let bypass = checked(&bypass).unwrap();
        for leg in [&vision, &bypass] {
            assert_eq!(
                GroundCandidateObservation::from_checked(request, Some(leg), None, false)
                    .continuation,
                GroundObservedContinuation::Unknown(GroundContinuationUnknown::NotExamined)
            );
        }
        assert!(!better_onward(&c, request, &vision, &bypass, &stop));
        let vision = verified_onward(&c, scope, &vision, &trail, &risk, true, &stop).unwrap();
        let bypass = verified_onward(&c, scope, &bypass, &trail, &risk, true, &stop).unwrap();
        assert!(better_onward(&c, request, &vision, &bypass, &stop));
        assert!(!better_onward(&c, request, &bypass, &vision, &stop));
        assert!(!better_onward(&c, request, &vision, &vision, &stop));
        assert!(!better_onward(&c, request, &vision, &bypass, &|| true));
        let wrong = GroundStaticJoinRequest {
            current: WorldPosition { map: 1, ..start },
            ..request
        };
        assert!(!better_onward(&c, wrong, &vision, &bypass, &stop));
        c.install_checked_horizon_route(bypass.segment.clone(), start.point);
        let step = c
            .next_step_with_3d_arrival(
                start,
                request.destination,
                request.acceptable_range,
                wow_navigation::LocomotionMode::Ground,
                request.use_3d_arrival,
            )
            .unwrap()
            .unwrap();
        assert!(c.strictly_clear_ground_step(start, step.next));
        assert!(trail.allows_replacement_step(start.point, step.next));
    }

    #[test]
    fn retained_static_prefix_stops_at_the_exact_obstruction() {
        let first = candidate(CandidateSource::RollingRetained, 1, known());
        assert!(first.admits_static_prefix());
        assert!(!first.admits_directed_rejoin());
        assert_eq!(first.provenance, CapturedProvenance::Unmapped);
        for reason in [
            CandidateAdmissibility::IncompleteProjectedHistory,
            CandidateAdmissibility::Specialized,
            CandidateAdmissibility::ProjectedHistory,
            CandidateAdmissibility::CurrentRisk,
            CandidateAdmissibility::ScopeMismatch,
        ] {
            assert!(
                !CandidateEvidence {
                    admissibility: reason,
                    ..first
                }
                .admits_static_prefix()
            );
        }
        assert!(
            !CandidateEvidence {
                reverses_checked_strip: true,
                ..first
            }
            .admits_static_prefix()
        );
        assert!(!candidate(CandidateSource::RollingRecovery, 1, known()).admits_static_prefix());
        let mut other = first;
        other.observation.endpoint.as_mut().unwrap().point.x += 1.;
        assert!(!other.admits_static_prefix());
        for kind in [
            GroundKnownNegativeKind::SeparationOnly,
            GroundKnownNegativeKind::LoadedSupportHole,
        ] {
            let GroundObservedContinuation::KnownNegative(mut key) = known() else {
                unreachable!()
            };
            key.kind = kind;
            assert!(
                !candidate(
                    first.source,
                    1,
                    GroundObservedContinuation::KnownNegative(key)
                )
                .admits_static_prefix()
            );
        }
    }

    #[test]
    fn shared_attempt_records_source_cancel_unknown_and_specialized_without_authority() {
        let trail = Trail::default();
        let risk = GroundRouteRisk::default();
        let diagnostic = GroundHorizonDiagnostic::default();
        for source in [
            CandidateSource::Ordinary,
            CandidateSource::VisionVia,
            CandidateSource::LocalAlternate,
            CandidateSource::StaticBypass,
            CandidateSource::ProgressConnector,
            CandidateSource::RollingRetained,
            CandidateSource::RollingVision,
            CandidateSource::RollingRecovery,
            CandidateSource::AheadStatic,
            CandidateSource::Shortcut,
        ] {
            let unknown = CandidateEvidence::observe_diagnostic(
                scope(),
                source,
                None,
                false,
                &trail,
                &risk,
                CandidateAttemptObservation {
                    diagnostic: Some(&diagnostic),
                    ..Default::default()
                },
            );
            assert_eq!(unknown.source, source);
            assert_eq!(
                unknown.admissibility,
                CandidateAdmissibility::NoCheckedFirst
            );
            assert_eq!(
                unknown.observation.continuation,
                GroundObservedContinuation::Unknown(GroundContinuationUnknown::Incomplete)
            );
            assert_eq!(unknown.provenance, CapturedProvenance::Unmapped);
            assert_eq!(unknown.summary()["movement_authority"], false);
            let cancelled = CandidateEvidence::observe_diagnostic(
                scope(),
                source,
                None,
                false,
                &trail,
                &risk,
                CandidateAttemptObservation {
                    cancelled: true,
                    ..Default::default()
                },
            );
            assert_eq!(
                cancelled.observation.continuation,
                GroundObservedContinuation::Cancelled
            );
            assert!(!cancelled.is_checked());
        }
        for source in [
            CandidateSource::Entrance,
            CandidateSource::FloorTransition,
            CandidateSource::TurningDeparture,
            CandidateSource::NecessaryRetreat,
            CandidateSource::Separation,
            CandidateSource::StructuralEscape,
            CandidateSource::ShortEscape,
            CandidateSource::GeometryFlank,
        ] {
            let specialized =
                CandidateEvidence::observe(scope(), source, None, false, &trail, &risk);
            assert_eq!(
                specialized.admissibility,
                CandidateAdmissibility::Specialized
            );
            assert!(!specialized.is_checked());
        }
        let mut old = candidate(CandidateSource::RollingRetained, 1, known());
        old.admissibility = CandidateAdmissibility::IncompleteProjectedHistory;
        let arriving = candidate(
            CandidateSource::RollingRecovery,
            2,
            GroundObservedContinuation::Arrived,
        );
        assert_eq!(
            compare(&old, &arriving).reason,
            ComparisonReason::IncomparableKeepIncumbent
        );
    }

    #[test]
    fn unknown_incomplete_and_unrelated_positive_tail_preserve_incumbent() {
        let incumbent = candidate(CandidateSource::Ordinary, 10, known());
        for outcome in [
            GroundObservedContinuation::Unknown(GroundContinuationUnknown::NotExamined),
            GroundObservedContinuation::Unknown(GroundContinuationUnknown::Incomplete),
            GroundObservedContinuation::Cancelled,
            GroundObservedContinuation::PositiveTail,
            known(),
        ] {
            let challenger = candidate(CandidateSource::VisionVia, 20, outcome);
            assert!(!compare(&incumbent, &challenger).challenger_preferred);
        }
        let arrived = candidate(
            CandidateSource::VisionVia,
            20,
            GroundObservedContinuation::Arrived,
        );
        assert_eq!(
            compare(&incumbent, &arrived).reason,
            ComparisonReason::ChallengerArrivedBeyondKnownNegative
        );
        let unknown = candidate(
            CandidateSource::Ordinary,
            10,
            GroundObservedContinuation::Unknown(GroundContinuationUnknown::NotExamined),
        );
        assert!(!compare(&unknown, &arrived).challenger_preferred);
    }

    #[test]
    fn exact_scope_and_vetoes_fence_comparison() {
        let incumbent = candidate(CandidateSource::Ordinary, 10, known());
        let arrived = candidate(
            CandidateSource::VisionVia,
            20,
            GroundObservedContinuation::Arrived,
        );
        for variant in 0..6 {
            let mut other = arrived;
            match variant {
                0 => other.scope.request.current.point.z += 3.,
                1 => other.scope.request.current.map += 1,
                2 => other.scope.request.destination.x += 1.,
                3 => other.scope.work += 1,
                4 => other.scope.installed_revision = Some(99),
                _ => other.scope.request.acceptable_range += 1.,
            }
            assert_eq!(
                compare(&incumbent, &other).reason,
                ComparisonReason::ScopeMismatch
            );
        }
        for veto in [
            CandidateAdmissibility::ProjectedHistory,
            CandidateAdmissibility::CurrentRisk,
            CandidateAdmissibility::NoCheckedFirst,
            CandidateAdmissibility::ScopeMismatch,
            CandidateAdmissibility::Specialized,
        ] {
            let mut other = arrived;
            other.admissibility = veto;
            assert_eq!(
                compare(&incumbent, &other).reason,
                ComparisonReason::NoCheckedChallenger
            );
        }
        let mut specialized = incumbent;
        specialized.admissibility = CandidateAdmissibility::Specialized;
        assert_eq!(
            compare(&specialized, &arrived).reason,
            ComparisonReason::IncumbentSpecialized
        );
    }

    #[test]
    fn shadow_enabled_and_disabled_leave_the_legacy_selector_identical() {
        use super::super::{RouteCandidateHints, select_valid_route_candidate};
        let via = Vec3::new(2., 3., 3.);
        let ordinary = candidate(CandidateSource::Ordinary, 10, known());
        let alternate = candidate(
            CandidateSource::VisionVia,
            20,
            GroundObservedContinuation::Arrived,
        );
        assert!(compare(&ordinary, &alternate).challenger_preferred);
        for legacy_preference in [false, true] {
            let run = |shadow_enabled| {
                let mut planned = Vec::new();
                let mut validated = Vec::new();
                let mut observed = Vec::new();
                let selected = select_valid_route_candidate(
                    RouteCandidateHints {
                        vision_via: None,
                        blocked_alternate: || None,
                    },
                    || Ok(()),
                    |candidate| {
                        planned.push(candidate);
                        Ok(candidate)
                    },
                    |candidate| {
                        validated.push(*candidate);
                        Ok(())
                    },
                    |_, _| panic!("fixture both valid"),
                    |_| Some(via),
                    |_, _| {
                        if shadow_enabled {
                            observed.push(compare(&ordinary, &alternate));
                        }
                        legacy_preference
                    },
                )
                .unwrap();
                (selected, planned, validated, observed)
            };
            let off = run(false);
            let on = run(true);
            assert_eq!((off.0, off.1, off.2), (on.0, on.1, on.2));
            assert!(off.3.is_empty());
            assert_eq!(on.3.len(), 1);
            assert!(on.3[0].challenger_preferred);
        }
    }

    #[test]
    fn initial_tie_is_stable_across_permutations() {
        let a = candidate(
            CandidateSource::Ordinary,
            10,
            GroundObservedContinuation::PositiveTail,
        );
        let b = candidate(
            CandidateSource::Ordinary,
            20,
            GroundObservedContinuation::PositiveTail,
        );
        let c = candidate(
            CandidateSource::VisionVia,
            1,
            GroundObservedContinuation::Arrived,
        );
        for pair in [[a, b], [b, a], [a, c], [c, a]] {
            let result = choose_initial(&pair, scope()).unwrap();
            assert_eq!(result.source, CandidateSource::Ordinary);
            assert_eq!(result.identity, 10);
        }
        let mut invalid = a;
        invalid.admissibility = CandidateAdmissibility::CurrentRisk;
        assert_eq!(choose_initial(&[invalid], scope()), None);
    }
}

// bounded current-only advisory set. Named support groups are distinct
// physical endpoints, not graph progression or actor observation.
#[derive(Clone, Debug)]
pub(super) struct StageAdvisoryCandidate {
    pub proof: CheckedGroundHorizon,
    pub token: wow_navigation::VisionAssetEvidence,
    pub support: wow_navigation::detour::SurfaceIdentity,
}
pub(super) fn stage_advisory(
    controller: &wow_navigation::MovementController,
    scope: CandidateScope,
    incumbent: &CheckedGroundHorizon,
    history: &Trail,
    risk: &GroundRouteRisk,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<StageAdvisoryCandidate>> {
    let old = extend_existing_candidate(controller, scope, incumbent, history, risk, stop, true)?;
    let e = CandidateEvidence::observe(
        scope,
        CandidateSource::Ordinary,
        Some(&old),
        false,
        history,
        risk,
    );
    if !e.is_checked()
        || e.reverses_checked_strip
        || !matches!(e.observation.continuation,GroundObservedContinuation::KnownNegative(k) if k.kind==GroundKnownNegativeKind::SeparationOnly)
    {
        return None;
    }
    let contacts = controller.separation_portal_normal_contacts(scope.request, &old, stop)?;
    let mut set = Vec::<StageAdvisoryCandidate>::new();
    for contact in contacts {
        if stop() {
            break;
        }
        let Ok(raw) = controller.plan_ground_route_via(
            scope.request.current,
            contact,
            scope.request.destination,
            stop,
        ) else {
            continue;
        };
        if history.returns(raw.points()) || !risk.allows_route(scope.request.current, raw.points())
        {
            continue;
        }
        let Some(first) = controller
            .checked_ground_horizon(&raw, scope.request, stop, |a, b| risk.allows_step(a, b))
        else {
            continue;
        };
        let Some(candidate) =
            extend_existing_candidate(controller, scope, &first, history, risk, stop, true)
        else {
            continue;
        };
        let proof = CandidateEvidence::observe(
            scope,
            CandidateSource::VisionVia,
            Some(&candidate),
            false,
            history,
            risk,
        );
        if !proof.is_checked() || proof.reverses_checked_strip {
            continue;
        }
        let relation = controller.stage_distinct_separation(scope.request, &old, &candidate, stop);
        if let Some((token, _, support)) = relation {
            let current = proof.observation.continuation;
            if set.iter().any(|old| {
                old.support == support
                    && old.proof.endpoint == candidate.endpoint
                    && GroundCandidateObservation::from_checked(
                        scope.request,
                        Some(&old.proof),
                        None,
                        false,
                    )
                    .continuation
                        == current
            }) {
                continue;
            }
            if set.len() >= 6 {
                break;
            }
            set.push(StageAdvisoryCandidate {
                proof: candidate,
                token,
                support,
            });
        }
    }
    (!stop()
        && !set.is_empty()
        && set.iter().all(|a| {
            a.token.current()
                && controller.candidate_continuation_assets_current(
                    scope.request,
                    &a.proof,
                    GroundCandidateObservation::from_checked(
                        scope.request,
                        Some(&a.proof),
                        None,
                        false,
                    )
                    .continuation,
                )
        }))
    .then_some(set)
}

// post-actual-crossing worker: independent current normal checked contact
// proof, fair first attempt per distinct named current support group.
pub(super) fn finish_stage_advisory(
    controller: &wow_navigation::MovementController,
    scope: CandidateScope,
    set: Vec<StageAdvisoryCandidate>,
    history: &Trail,
    risk: &GroundRouteRisk,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<(CheckedGroundHorizon, wow_navigation::VisionAssetEvidence)> {
    use wow_domain::{Vec3, WorldPosition};
    use wow_navigation::{VisionAssetEvidence, detour::RouteSurface};
    #[derive(Clone)]
    struct Node {
        pose: WorldPosition,
        trail: Trail,
        points: Vec<Vec3>,
        surfaces: Vec<Option<RouteSurface>>,
        assets: Option<VisionAssetEvidence>,
    }

    let mut groups = Vec::<Vec<StageAdvisoryCandidate>>::new();
    for candidate in set {
        if let Some(g) = groups
            .iter_mut()
            .find(|g| g[0].support == candidate.support)
        {
            g.push(candidate);
        } else {
            groups.push(vec![candidate]);
        }
    }
    // First actual distinct support group before revisiting same-support contacts.
    let mut order = Vec::new();
    while groups.iter().any(|g| !g.is_empty()) {
        for g in &mut groups {
            if !g.is_empty() {
                order.push(g.remove(0));
            }
        }
    }
    for mut item in order {
        if stop() {
            return None;
        }
        let original =
            GroundCandidateObservation::from_checked(scope.request, Some(&item.proof), None, false);
        let GroundObservedContinuation::KnownNegative(blocker) = original.continuation else {
            continue;
        };
        if !item.token.current()
            || !controller.candidate_continuation_assets_current(
                scope.request,
                &item.proof,
                original.continuation,
            )
            || !controller.rebase_checked_ground_horizon(&mut item.proof, scope.request.current)
        {
            continue;
        }
        let e = CandidateEvidence::observe(
            scope,
            CandidateSource::VisionVia,
            Some(&item.proof),
            false,
            history,
            risk,
        );
        if !e.is_checked()
            || e.reverses_checked_strip
            || e.observation.continuation != original.continuation
        {
            continue;
        }
        let mut projected = history.clone();
        let mut here = scope.request.current;
        let mut leg = &item.proof;
        while let Some(next) =
            projected.projected_exact_suffix(leg.segment.points(), here.point, leg.endpoint.point)
        {
            projected = next;
            here = leg.endpoint;
            if let Some(next) = leg.prepared.as_deref() {
                leg = next;
            } else {
                break;
            }
        }
        if here != blocker.from {
            continue;
        }
        let next_request = GroundStaticJoinRequest {
            current: here,
            ..scope.request
        };
        let root = Node {
            pose: here,
            trail: projected,
            points: vec![here.point],
            surfaces: vec![None],
            assets: None,
        };
        let extend = |node: &Node, bearing: f32, reach: f32| -> Option<Node> {
            if stop() {
                return None;
            }
            let (sin, cos) = bearing.sin_cos();
            let target = Vec3::new(
                node.pose.point.x + cos * reach,
                node.pose.point.y + sin * reach,
                node.pose.point.z,
            );
            let (next, token, _, before, after) =
                controller.checked_surface_contact(node.pose, target, 0.7, stop)?;
            let points = [node.pose.point, next.point];
            if !risk.allows_step(node.pose, next.point)
                || node.trail.returns_checked_horizon(&points)
                || node.trail.reverses_recent_departure(&points)
            {
                return None;
            }
            let trail = node
                .trail
                .projected_exact_suffix(&points, node.pose.point, next.point)?;
            let mut assets = node.assets.clone().unwrap_or_else(|| token.clone());
            if !assets.include_current_survey(&token) || !assets.current() {
                return None;
            }
            let mut points = node.points.clone();
            points.push(next.point);
            let mut surfaces = node.surfaces.clone();
            if let Some(current) = surfaces.last_mut() {
                if let Some(current) = *current {
                    if !current.same_ground_identity(before) {
                        return None;
                    }
                } else {
                    *current = Some(before);
                }
            }
            surfaces.push(Some(after));
            Some(Node {
                pose: next,
                trail,
                points,
                surfaces,
                assets: Some(assets),
            })
        };
        let heading = (blocker.to.y - here.point.y).atan2(blocker.to.x - here.point.x);
        let mut arrival = None;
        // Fair first proof per support group. No coordinate rank or known winner.
        for angle in [90_f32, -90., 75., -75., 105., -105.] {
            if stop() {
                return None;
            }
            let Some(first) = extend(&root, heading + angle.to_radians(), 0.7) else {
                continue;
            };
            if first.pose.point.distance(scope.request.destination)
                <= scope.request.acceptable_range
            {
                arrival = Some(first);
                break;
            }
            let h = (scope.request.destination.y - first.pose.point.y)
                .atan2(scope.request.destination.x - first.pose.point.x);
            if let Some(next) = extend(&first, h, 0.7) {
                if next.pose.point.distance(scope.request.destination)
                    <= scope.request.acceptable_range
                {
                    arrival = Some(next);
                    break;
                }
                let h = (scope.request.destination.y - next.pose.point.y)
                    .atan2(scope.request.destination.x - next.pose.point.x);
                if let Some(last) = extend(&next, h, 2.)
                    && last.pose.point.distance(scope.request.destination)
                        <= scope.request.acceptable_range
                {
                    arrival = Some(last);
                    break;
                }
            }
            // The first current independent shoulder opportunity was evaluated.
            // Give the next distinct support group its opportunity before optional variants.
            break;
        }
        let Some(arrival) = arrival else {
            continue;
        };
        let Some(assets) = arrival.assets else {
            continue;
        };
        let Some(next) = controller.stage_local_arrival(
            next_request,
            arrival.points,
            arrival.surfaces,
            assets,
            stop,
            |a, b| risk.allows_step(a, b),
        ) else {
            continue;
        };
        let mut terminal = &mut item.proof;
        while terminal.prepared.is_some() {
            terminal = terminal.prepared.as_deref_mut().unwrap();
        }
        terminal.prepared = Some(Box::new(next));
        let final_e = CandidateEvidence::observe(
            scope,
            CandidateSource::VisionVia,
            Some(&item.proof),
            false,
            history,
            risk,
        );
        if final_e.is_checked()
            && !final_e.reverses_checked_strip
            && final_e.observation.continuation == GroundObservedContinuation::Arrived
            && final_e.observation.checked_strips <= 4
            && item.token.current()
            && controller.candidate_continuation_assets_current(
                scope.request,
                &item.proof,
                GroundObservedContinuation::Arrived,
            )
            && !stop()
        {
            return Some((item.proof, item.token));
        }
    }
    None
}

pub(super) fn stage_arrival_current(
    controller: &wow_navigation::MovementController,
    scope: CandidateScope,
    proof: &CheckedGroundHorizon,
    history: &Trail,
    risk: &GroundRouteRisk,
) -> bool {
    let e = CandidateEvidence::observe(
        scope,
        CandidateSource::VisionVia,
        Some(proof),
        false,
        history,
        risk,
    );
    e.is_checked()
        && !e.reverses_checked_strip
        && e.observation.continuation == GroundObservedContinuation::Arrived
        && controller.candidate_continuation_assets_current(
            scope.request,
            proof,
            GroundObservedContinuation::Arrived,
        )
}
