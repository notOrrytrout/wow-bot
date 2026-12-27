//! Bounded, advisory local-geometry history for ordinary grounded travel.
//! The sensor never owns movement, searches for routes, or authorizes a step.
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
use tokio::task::JoinHandle;
use wow_domain::{
    EntityId, MissionRevision, MovementEpoch, MovementId, OwnershipGeneration, PermissionRevision,
    StateRevision, ValidityStamp, WorkerGeneration, WorldPosition,
};
use wow_navigation::environment::{EnvironmentTables, LocalEnvironmentEvidence};
use wow_navigation::{
    MovementController,
    detour::{
        LocalVisionFrame, VISION_MAX_AGE as MAX_AGE, VISION_MAX_FACING_DELTA as MAX_FACING_DELTA,
        VISION_MAX_ORIGIN_DELTA as MAX_CONTEXT_DISTANCE, VISION_UPDATE_INTERVAL as SAMPLE_INTERVAL,
    },
};
use wow_policy::questing::tasks::QuestWorkId;
use wow_state::position::MovementProvenance;

const HISTORY_CAPACITY: usize = 10;
const REPLAN_COOLDOWN: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct VisionOwner {
    movement: MovementId,
    epoch: MovementEpoch,
    ownership: OwnershipGeneration,
    mission: MissionRevision,
    permission: PermissionRevision,
    worker: WorkerGeneration,
    mover: EntityId,
    route_revision: Option<u64>,
}

impl VisionOwner {
    /// State revision is deliberately excluded: unrelated world observations
    /// must not invalidate local frames, but all movement/authority fences do.
    pub(super) fn new(
        movement: MovementId,
        mover: EntityId,
        stamp: ValidityStamp,
        route_revision: Option<u64>,
    ) -> Self {
        Self {
            movement,
            epoch: stamp.movement,
            ownership: stamp.ownership,
            mission: stamp.mission,
            permission: stamp.permission,
            worker: stamp.worker,
            mover,
            route_revision,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct VisionContext {
    pub(super) owner: VisionOwner,
    pub(super) origin: WorldPosition,
    /// Travel heading, using the installed route's current waypoint if known.
    pub(super) facing: f32,
    /// Time of the accepted operational pose, not necessarily a server echo.
    pub(super) position_observed_at: Instant,
    /// Origin provenance is retained on the request and on the recorded frame.
    pub(super) position_provenance: MovementProvenance,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum VisionRouteState {
    Planning,
    Progressing,
    Stalled,
    Failed,
}

/// Exact observed giver bound to semantic quest work and world entry. This
/// is a local-static query target, not an entrance or server phase proof.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct GiverEnvironmentTarget {
    pub(super) giver: EntityId,
    pub(super) entry: u32,
    pub(super) position: WorldPosition,
    pub(super) quest: Option<u32>,
    pub(super) work: QuestWorkId,
    pub(super) world_entry: StateRevision,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct EnvironmentRequest {
    pub(super) travel: bool,
    pub(super) giver: Option<GiverEnvironmentTarget>,
    pub(super) tables: Option<&'static EnvironmentTables>,
}

#[derive(Clone, Copy, Debug)]
struct VisionRequest {
    sequence: u64,
    context: VisionContext,
    requested_at: Instant,
    giver: Option<GiverEnvironmentTarget>,
    travel_environment: bool,
}

#[derive(Default)]
struct VisionScan {
    frame: Option<LocalVisionFrame>,
    environment: Option<LocalEnvironmentEvidence>,
    giver_environment: Option<LocalEnvironmentEvidence>,
}

pub(super) struct GiverEnvironmentObservation<'a> {
    pub(super) player: Option<&'a LocalEnvironmentEvidence>,
    pub(super) giver: Option<&'a LocalEnvironmentEvidence>,
    pub(super) player_provenance: MovementProvenance,
}

struct VisionRecord {
    request: VisionRequest,
    /// An unsuccessful scan is still a frame in the history: unknown cannot
    /// bridge two verified blocked samples.
    frame: Option<LocalVisionFrame>,
    environment: Option<LocalEnvironmentEvidence>,
    giver_environment: Option<LocalEnvironmentEvidence>,
}

struct VisionJob {
    request: VisionRequest,
    task: JoinHandle<VisionScan>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VisionSampleStatus {
    Available,
    Pending,
    NoSample,
    InvalidatedSample,
    UnavailableSample,
    StaleSample,
}

impl VisionSampleStatus {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Pending => "pending",
            Self::NoSample => "no_sample",
            Self::InvalidatedSample => "invalidated_sample",
            Self::UnavailableSample => "unavailable_sample",
            Self::StaleSample => "stale_sample",
        }
    }
}

pub(super) struct LocalVisionHistory {
    context: Option<VisionContext>,
    frames: VecDeque<VisionRecord>,
    next_sequence: u64,
    last_requested_at: Option<Instant>,
    pending: Option<VisionRequest>,
    job: Option<VisionJob>,
    last_replan_at: Option<Instant>,
}

impl Default for LocalVisionHistory {
    fn default() -> Self {
        Self {
            context: None,
            frames: VecDeque::with_capacity(HISTORY_CAPACITY),
            next_sequence: 1,
            last_requested_at: None,
            pending: None,
            job: None,
            last_replan_at: None,
        }
    }
}

impl LocalVisionHistory {
    /// Invalidate evidence and request tokens, but retain the outstanding job
    /// until drained and retain the rate limits across route/ownership changes.
    /// A running blocking task cannot be reliably interrupted by abort().
    pub(super) fn clear(&mut self) {
        self.context = None;
        self.frames.clear();
        self.pending = None;
    }

    /// Poll at the existing movement cadence. At most one cache-local sensor
    /// job per lane can be in flight; never wait for an unfinished blocking
    /// scan in the movement scheduler.
    pub(super) async fn update(
        &mut self,
        controller: &MovementController,
        context: VisionContext,
        environment_request: EnvironmentRequest,
    ) {
        self.refresh_context(context, Instant::now());
        if self.job.as_ref().is_some_and(|job| job.task.is_finished()) {
            let job = self.job.take().expect("completed vision job");
            let mut scan = job.task.await.unwrap_or_default();
            if job.request.giver != environment_request.giver
                || environment_request.tables.is_none()
            {
                scan.giver_environment = None;
            }
            self.record_scan(job.request, context, Instant::now(), scan);
        }
        if self.job.is_some() {
            return;
        }
        if let Some(request) =
            self.begin_sample_with_environment(context, Instant::now(), environment_request)
        {
            let controller = controller.clone();
            let origin = request.context.origin;
            let facing = request.context.facing;
            let route_revision = request.context.owner.route_revision;
            self.job = Some(VisionJob {
                request,
                task: tokio::task::spawn_blocking(move || {
                    // Preserve existing mount-sample order and frame work.
                    let mut environment = environment_request
                        .travel
                        .then_some(environment_request.tables)
                        .flatten()
                        .map(|tables| controller.local_environment(origin, tables));
                    let frame =
                        controller.sample_local_vision_for_route(origin, facing, route_revision);
                    // Extra diagnostic sampling is optional in this same job.
                    // If existing work consumed the cadence, report Unknown
                    // rather than extending it with another sample or wait.
                    if !environment_request.travel
                        && request.giver.is_some()
                        && request.requested_at.elapsed() < SAMPLE_INTERVAL / 2
                    {
                        environment = environment_request
                            .tables
                            .map(|tables| controller.local_environment(origin, tables));
                    }
                    let giver_environment = (request.requested_at.elapsed() < SAMPLE_INTERVAL)
                        .then_some(environment_request.tables)
                        .flatten()
                        .zip(request.giver)
                        .map(|(tables, giver)| {
                            controller.local_environment(giver.position, tables)
                        });
                    VisionScan {
                        frame,
                        environment,
                        giver_environment,
                    }
                }),
            });
        }
    }

    fn refresh_context(&mut self, context: VisionContext, now: Instant) -> bool {
        if !context_valid(context, now) {
            self.clear();
            return false;
        }
        if self
            .context
            .is_none_or(|previous| !same_context(previous, context))
        {
            self.clear();
            self.context = Some(context);
        }
        true
    }

    #[cfg(test)]
    fn begin_sample(&mut self, context: VisionContext, now: Instant) -> Option<VisionRequest> {
        self.begin_sample_with_environment(context, now, EnvironmentRequest::default())
    }

    /// Deterministically hold an admitted advisory scan and complete it
    /// without a frame. Tests still exercise the production update/poll
    /// path, rather than sleeping or changing scan timing.
    #[cfg(test)]
    pub(super) fn hold_test_sample(
        &mut self,
        context: VisionContext,
        now: Instant,
    ) -> tokio::sync::oneshot::Sender<()> {
        let request = self.begin_sample(context, now).expect("fresh test scan");
        assert!(self.job.is_none());
        let (release, held) = tokio::sync::oneshot::channel();
        self.job = Some(VisionJob {
            request,
            task: tokio::spawn(async move {
                let _ = held.await;
                VisionScan::default()
            }),
        });
        release
    }

    #[cfg(test)]
    pub(super) fn test_sample_finished(&self) -> bool {
        self.job.as_ref().is_some_and(|job| job.task.is_finished())
    }

    fn begin_sample_with_environment(
        &mut self,
        context: VisionContext,
        now: Instant,
        environment_request: EnvironmentRequest,
    ) -> Option<VisionRequest> {
        if !self.refresh_context(context, now)
            || self.pending.is_some()
            || self.last_requested_at.is_some_and(|previous| {
                now.checked_duration_since(previous)
                    .is_none_or(|age| age < SAMPLE_INTERVAL)
            })
        {
            return None;
        }
        let request = VisionRequest {
            sequence: self.next_sequence,
            context,
            requested_at: now,
            giver: environment_request.giver,
            travel_environment: environment_request.travel,
        };
        self.next_sequence = self.next_sequence.wrapping_add(1).max(1);
        self.last_requested_at = Some(now);
        self.pending = Some(request);
        Some(request)
    }

    #[cfg(test)]
    fn record(
        &mut self,
        request: VisionRequest,
        current: VisionContext,
        now: Instant,
        frame: Option<LocalVisionFrame>,
    ) -> bool {
        self.record_scan(
            request,
            current,
            now,
            VisionScan {
                frame,
                ..Default::default()
            },
        )
    }

    fn record_scan(
        &mut self,
        request: VisionRequest,
        current: VisionContext,
        now: Instant,
        scan: VisionScan,
    ) -> bool {
        let VisionScan {
            frame,
            environment,
            giver_environment,
        } = scan;
        if self
            .pending
            .is_none_or(|expected| expected.sequence != request.sequence)
        {
            return false;
        }
        self.pending = None;
        if !self.refresh_context(current, now)
            || !same_context(request.context, current)
            || current.position_observed_at < request.context.position_observed_at
            || !within_age(request.requested_at, now)
        {
            self.frames.clear();
            return false;
        }
        // Include time queued for a blocking thread, not just scan time. A
        // failed, stale or mismatched result is a gap rather than a blockage.
        let frame = frame.filter(|frame| {
            frame.sampled_at >= request.requested_at
                && within_age(frame.sampled_at, now)
                && within_age(request.context.position_observed_at, frame.sampled_at)
                && frame.origin == request.context.origin
                && facing_matches(frame.facing, request.context.facing)
                && frame.is_fresh(now, current.origin, current.facing)
        });
        if self.frames.len() == HISTORY_CAPACITY {
            self.frames.pop_front();
        }
        self.frames.push_back(VisionRecord {
            request,
            frame,
            environment,
            giver_environment,
        });
        true
    }

    #[cfg(test)]
    pub(super) fn record_test_frame(
        &mut self,
        context: VisionContext,
        requested_at: Instant,
        now: Instant,
        frame: Option<LocalVisionFrame>,
    ) -> bool {
        self.begin_sample(context, requested_at)
            .is_some_and(|request| self.record(request, context, now, frame))
    }

    pub(super) fn sample_status(
        &self,
        current: VisionContext,
        now: Instant,
    ) -> (VisionSampleStatus, Option<u128>) {
        let age_ms = self.job.as_ref().map(|job| {
            now.saturating_duration_since(job.request.requested_at)
                .as_millis()
        });
        let status = if self.latest_fresh(current, now).is_some() {
            VisionSampleStatus::Available
        } else if let Some(job) = &self.job {
            if self
                .pending
                .is_some_and(|request| request.sequence == job.request.sequence)
                && same_context(job.request.context, current)
                && within_age(job.request.requested_at, now)
            {
                VisionSampleStatus::Pending
            } else {
                VisionSampleStatus::InvalidatedSample
            }
        } else if let Some(record) = self.frames.back() {
            if record.frame.is_none() {
                VisionSampleStatus::UnavailableSample
            } else {
                VisionSampleStatus::StaleSample
            }
        } else {
            VisionSampleStatus::NoSample
        };
        (status, age_ms)
    }

    pub(super) fn latest(&self) -> Option<&LocalVisionFrame> {
        self.frames.back()?.frame.as_ref()
    }

    /// The first ordinary admission may allow a pending initial scan one bounded
    /// grace period. Never wait on an invalidated or failed request.
    pub(super) fn initial_sample_pending(&self, current: VisionContext, now: Instant) -> bool {
        self.frames.is_empty()
            && context_valid(current, now)
            && self.pending.is_some_and(|request| {
                same_context(request.context, current)
                    && current.position_observed_at >= request.context.position_observed_at
                    && now
                        .checked_duration_since(request.requested_at)
                        .is_some_and(|age| age < SAMPLE_INTERVAL)
            })
    }

    /// Use only the most recent frame in the same fresh movement context.
    /// An unknown observation or a change of owner never exposes an older
    /// frame to a new route admission. Return the provenance of the sampled
    /// origin, not that of the current operational pose.
    pub(super) fn latest_environment(
        &self,
        current: VisionContext,
        now: Instant,
    ) -> Option<&wow_navigation::environment::LocalEnvironmentEvidence> {
        self.latest_fresh(current, now)?;
        let record = self.frames.back()?;
        if !record.request.travel_environment {
            return None;
        }
        record
            .environment
            .as_ref()
            .filter(|evidence| evidence.is_fresh(now, current.origin))
    }

    pub(super) fn latest_giver_environment(
        &self,
        current: VisionContext,
        giver: GiverEnvironmentTarget,
        now: Instant,
    ) -> Option<GiverEnvironmentObservation<'_>> {
        let record = self.frames.back()?;
        if !context_valid(current, now)
            || !same_context(record.request.context, current)
            || current.position_observed_at < record.request.context.position_observed_at
            || !within_age(record.request.requested_at, now)
            || record.request.giver != Some(giver)
        {
            return None;
        }
        Some(GiverEnvironmentObservation {
            player: record
                .environment
                .as_ref()
                .filter(|value| value.is_fresh(now, current.origin)),
            giver: record
                .giver_environment
                .as_ref()
                .filter(|value| value.is_fresh(now, giver.position)),
            player_provenance: record.request.context.position_provenance,
        })
    }

    pub(super) fn latest_fresh(
        &self,
        current: VisionContext,
        now: Instant,
    ) -> Option<(&LocalVisionFrame, MovementProvenance)> {
        let record = self.frames.back()?;
        let frame = self.latest()?;
        (context_valid(current, now)
            && same_context(record.request.context, current)
            && current.position_observed_at >= record.request.context.position_observed_at
            && within_age(record.request.requested_at, now)
            && frame.is_fresh(now, current.origin, current.facing))
        .then_some((frame, record.request.context.position_provenance))
    }

    /// Consume a bounded suggestion to ask the existing route planner for a
    /// new safe path. Only a caller-confirmed failed or stalled route may act
    /// on this advisory evidence. A progressing or pending route always wins.
    fn replan_allowed(
        &mut self,
        current: VisionContext,
        now: Instant,
        route_state: VisionRouteState,
        last_progress_at: Instant,
    ) -> bool {
        self.refresh_context(current, now)
            && matches!(
                route_state,
                VisionRouteState::Stalled | VisionRouteState::Failed
            )
            && last_progress_at <= now
            && !self.last_replan_at.is_some_and(|previous| {
                now.checked_duration_since(previous)
                    .is_none_or(|age| age < REPLAN_COOLDOWN)
            })
    }

    pub(super) fn exact_obstruction_status(
        &self,
        current: VisionContext,
        now: Instant,
    ) -> &'static str {
        use wow_navigation::detour::VisionOriginSupport;
        let Some((frame, _)) = self.latest_fresh(current, now) else {
            return if self.frames.is_empty() {
                "missing_frame"
            } else {
                "stale_or_mismatched_frame"
            };
        };
        match frame.origin_support {
            VisionOriginSupport::MissingOrAmbiguous => "missing_or_ambiguous_surface",
            VisionOriginSupport::OffsetUnverified => "origin_offset_unverified",
            _ if frame.ranked_verified_openings().is_empty() => "no_verified_opening",
            _ => "verified_opening_not_admitted",
        }
    }

    /// A fresh exact collision is stronger than two advisory blocked scans.
    /// Still require a fresh connected opening and the same recovery cooldown.
    pub(super) fn should_replan_exact_obstruction(
        &mut self,
        current: VisionContext,
        now: Instant,
        last_progress_at: Instant,
    ) -> bool {
        if !self.replan_allowed(current, now, VisionRouteState::Failed, last_progress_at)
            || !self
                .latest_fresh(current, now)
                .is_some_and(|(frame, _)| !frame.ranked_verified_openings().is_empty())
        {
            return false;
        }
        self.last_replan_at = Some(now);
        true
    }

    /// The exact step's known missing start polygon admits a bounded search,
    /// not movement. Physical WMO and connected landing proof are checked by
    /// the route worker. This shares the normal repair cooldown.
    pub(super) fn should_replan_structural_departure(
        &mut self,
        current: VisionContext,
        now: Instant,
        last_progress_at: Instant,
    ) -> bool {
        if !current.position_provenance.is_server()
            || !self.replan_allowed(current, now, VisionRouteState::Failed, last_progress_at)
        {
            return false;
        }
        self.last_replan_at = Some(now);
        true
    }

    pub(super) fn should_replan_short_obstruction(
        &mut self,
        current: VisionContext,
        now: Instant,
        last_progress_at: Instant,
    ) -> bool {
        use wow_navigation::detour::VisionOriginSupport;
        if !self.replan_allowed(current, now, VisionRouteState::Failed, last_progress_at)
            || !self.latest_fresh(current, now).is_some_and(|(frame, _)| {
                matches!(
                    frame.origin_support,
                    VisionOriginSupport::Navmesh | VisionOriginSupport::VerifiedContact
                ) && frame.ranked_verified_openings().is_empty()
            })
        {
            return false;
        }
        self.last_replan_at = Some(now);
        true
    }

    pub(super) fn should_replan(
        &mut self,
        current: VisionContext,
        now: Instant,
        route_state: VisionRouteState,
        last_progress_at: Instant,
    ) -> bool {
        if !self.replan_allowed(current, now, route_state, last_progress_at) {
            return false;
        }
        let mut records = self.frames.iter().rev();
        let (Some(newer), Some(older)) = (records.next(), records.next()) else {
            return false;
        };
        let Some((older_frame, newer_frame)) = older.frame.as_ref().zip(newer.frame.as_ref())
        else {
            return false;
        };
        let verified = |record: &VisionRecord, frame: &LocalVisionFrame| {
            record.request.requested_at >= last_progress_at
                && within_age(record.request.requested_at, now)
                && same_context(record.request.context, current)
                && current.position_observed_at >= record.request.context.position_observed_at
                && frame.is_fresh(now, current.origin, current.facing)
                && !frame.drop_ahead
                && frame.verified_center_blocked()
        };
        if newer.request.sequence == older.request.sequence
            || newer
                .request
                .requested_at
                .checked_duration_since(older.request.requested_at)
                .is_none_or(|age| age < SAMPLE_INTERVAL)
            || !same_context(newer.request.context, older.request.context)
            || !verified(older, older_frame)
            || !verified(newer, newer_frame)
            || older_frame.sampled_at >= newer_frame.sampled_at
        {
            return false;
        }
        self.last_replan_at = Some(now);
        true
    }
}

fn within_age(then: Instant, now: Instant) -> bool {
    now.checked_duration_since(then)
        .is_some_and(|age| age <= MAX_AGE)
}

fn context_valid(context: VisionContext, now: Instant) -> bool {
    context.owner.mover != EntityId(0)
        && context.origin.point.is_finite()
        && context.facing.is_finite()
        && within_age(context.position_observed_at, now)
}

fn facing_matches(left: f32, right: f32) -> bool {
    let delta = (left - right + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU)
        - std::f32::consts::PI;
    delta.is_finite() && delta.abs() <= MAX_FACING_DELTA
}

fn same_context(left: VisionContext, right: VisionContext) -> bool {
    left.owner == right.owner
        && left.origin.map == right.origin.map
        && left.origin.point.distance(right.origin.point) <= MAX_CONTEXT_DISTANCE
        && facing_matches(left.facing, right.facing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::Vec3;
    use wow_navigation::detour::{VISION_COLUMNS, VISION_RANGE_YARDS, VISION_ROWS, VisionCell};

    fn context(now: Instant) -> VisionContext {
        VisionContext {
            owner: VisionOwner::new(
                MovementId(4),
                EntityId(12),
                ValidityStamp::default(),
                Some(1),
            ),
            origin: WorldPosition {
                map: 1,
                point: Vec3::default(),
                orientation: 0.,
            },
            facing: 0.,
            position_observed_at: now,
            position_provenance: MovementProvenance::Server,
        }
    }

    fn frame(request: VisionRequest, middle: VisionCell) -> LocalVisionFrame {
        let mut cells = [[VisionCell::Clear; VISION_COLUMNS]; VISION_ROWS];
        cells[0][VISION_COLUMNS / 2] = middle;
        LocalVisionFrame {
            surface_anchor_z: Some(request.context.origin.point.z),
            origin_support: wow_navigation::detour::VisionOriginSupport::Navmesh,
            origin: request.context.origin,
            facing: request.context.facing,
            sampled_at: request.requested_at,
            cells,
            ground_heights: [[Some(0.); VISION_COLUMNS]; VISION_ROWS],
            static_clearance: [[wow_navigation::vmap::StaticClearance::Unknown; VISION_COLUMNS];
                VISION_ROWS],
            center_clearance_yards: if middle == VisionCell::Clear {
                VISION_RANGE_YARDS
            } else {
                0.
            },
            left_clearance_yards: VISION_RANGE_YARDS,
            right_clearance_yards: VISION_RANGE_YARDS,
            drop_ahead: middle == VisionCell::UnsafeDrop,
        }
    }

    fn sample(
        history: &mut LocalVisionHistory,
        context: VisionContext,
        now: Instant,
        middle: Option<VisionCell>,
    ) {
        let request = history.begin_sample(context, now).expect("sample is due");
        assert!(history.record(
            request,
            context,
            now,
            middle.map(|cell| frame(request, cell))
        ));
    }

    #[test]
    fn diagnostic_status_distinguishes_unavailable_and_expired_samples() {
        let now = Instant::now();
        let pose = context(now);
        let mut history = LocalVisionHistory::default();
        assert_eq!(
            history.sample_status(pose, now).0,
            VisionSampleStatus::NoSample
        );
        sample(&mut history, pose, now, None);
        assert_eq!(
            history.sample_status(pose, now).0,
            VisionSampleStatus::UnavailableSample
        );
        let next = now + SAMPLE_INTERVAL;
        let pose = VisionContext {
            position_observed_at: next,
            ..pose
        };
        sample(&mut history, pose, next, Some(VisionCell::Clear));
        assert_eq!(
            history.sample_status(pose, next).0,
            VisionSampleStatus::Available
        );
        let late = next + MAX_AGE + Duration::from_millis(1);
        let pose = VisionContext {
            position_observed_at: late,
            ..pose
        };
        assert_eq!(
            history.sample_status(pose, late).0,
            VisionSampleStatus::StaleSample
        );
    }

    #[test]
    fn exact_collision_requires_verified_opening_and_respects_cooldown() {
        let now = Instant::now();
        let pose = context(now);
        let mut history = LocalVisionHistory::default();
        let request = history.begin_sample(pose, now).unwrap();
        let mut observed = frame(request, VisionCell::Blocked);
        assert!(history.record(request, pose, now, Some(observed.clone())));
        assert!(!history.should_replan_exact_obstruction(pose, now, now));
        history.clear();
        let next = now + SAMPLE_INTERVAL;
        let pose = VisionContext {
            position_observed_at: next,
            ..pose
        };
        let request = history.begin_sample(pose, next).unwrap();
        observed.sampled_at = next;
        observed.static_clearance =
            [[wow_navigation::vmap::StaticClearance::Clear; VISION_COLUMNS]; VISION_ROWS];
        assert!(history.record(request, pose, next, Some(observed)));
        assert!(!history.should_replan(pose, next, VisionRouteState::Failed, now));
        assert!(history.should_replan_exact_obstruction(pose, next, now));
        assert!(!history.should_replan_exact_obstruction(pose, next, now));
    }

    #[test]
    fn short_obstruction_admission_requires_fresh_supported_origin_and_shares_cooldown() {
        let now = Instant::now();
        let pose = context(now);
        let mut history = LocalVisionHistory::default();
        assert!(!history.should_replan_short_obstruction(pose, now, now));
        let request = history.begin_sample(pose, now).unwrap();
        let mut observed = frame(request, VisionCell::Blocked);
        observed.origin_support = wow_navigation::detour::VisionOriginSupport::OffsetUnverified;
        assert!(history.record(request, pose, now, Some(observed)));
        assert!(!history.should_replan_short_obstruction(pose, now, now));
        history.clear();
        let next = now + SAMPLE_INTERVAL;
        let pose = VisionContext {
            position_observed_at: next,
            ..pose
        };
        let request = history.begin_sample(pose, next).unwrap();
        let observed = frame(request, VisionCell::Blocked);
        assert!(history.record(request, pose, next, Some(observed)));
        assert!(history.should_replan_short_obstruction(pose, next, now));
        assert!(!history.should_replan_short_obstruction(pose, next, now));
        assert!(!history.should_replan_short_obstruction(
            pose,
            next + MAX_AGE + Duration::from_millis(1),
            now
        ));
    }

    #[test]
    fn structural_departure_admission_is_bounded_by_fresh_context_and_cooldown() {
        let now = Instant::now();
        let pose = context(now);
        let mut history = LocalVisionHistory::default();
        assert!(!history.should_replan_structural_departure(
            VisionContext {
                position_provenance: MovementProvenance::BotPrediction,
                ..pose
            },
            now,
            now
        ));
        assert!(history.should_replan_structural_departure(pose, now, now));
        assert!(!history.should_replan_structural_departure(pose, now, now));
        assert!(!history.should_replan_structural_departure(
            pose,
            now + MAX_AGE + Duration::from_millis(1),
            now
        ));
    }

    #[test]
    fn initial_admission_waits_only_for_a_matching_pending_first_sample_within_grace() {
        let start = Instant::now();
        let pose = context(start);
        let mut history = LocalVisionHistory::default();
        assert!(!history.initial_sample_pending(pose, start));
        let request = history.begin_sample(pose, start).unwrap();
        assert!(history.initial_sample_pending(pose, start));
        assert!(!history.initial_sample_pending(pose, start + SAMPLE_INTERVAL));
        let mut other = pose;
        other.origin.map = 2;
        assert!(!history.initial_sample_pending(other, start));
        assert!(history.record(request, pose, start, None));
        assert!(!history.initial_sample_pending(pose, start));
        history.begin_sample(pose, start + SAMPLE_INTERVAL).unwrap();
        assert!(!history.initial_sample_pending(pose, start + SAMPLE_INTERVAL));
    }

    #[test]
    fn history_throttles_and_bounds_distinct_scans() {
        let start = Instant::now();
        let mut history = LocalVisionHistory::default();
        let mut pose = context(start);
        let request = history.begin_sample(pose, start).unwrap();
        assert!(
            history
                .begin_sample(pose, start + SAMPLE_INTERVAL)
                .is_none(),
            "only one outstanding request"
        );
        assert!(history.record(
            request,
            pose,
            start,
            Some(frame(request, VisionCell::Blocked))
        ));
        assert!(
            !history.record(
                request,
                pose,
                start,
                Some(frame(request, VisionCell::Blocked))
            ),
            "duplicate result rejected"
        );
        assert!(
            history
                .begin_sample(pose, start + SAMPLE_INTERVAL - Duration::from_millis(1))
                .is_none()
        );
        for index in 1..=20 {
            let now = start + SAMPLE_INTERVAL * index;
            pose.position_observed_at = now;
            sample(&mut history, pose, now, Some(VisionCell::Clear));
        }
        assert_eq!(history.frames.len(), HISTORY_CAPACITY);
        assert_eq!(history.frames.front().unwrap().request.sequence, 12);
        assert!(!history.latest().unwrap().verified_center_blocked());
    }

    #[test]
    fn fresh_route_admission_retains_sampled_pose_provenance_and_owner() {
        let start = Instant::now();
        let pose = VisionContext {
            position_provenance: MovementProvenance::BotPrediction,
            ..context(start)
        };
        let mut history = LocalVisionHistory::default();
        sample(&mut history, pose, start, Some(VisionCell::Clear));
        let confirmed = VisionContext {
            position_provenance: MovementProvenance::Server,
            position_observed_at: start + SAMPLE_INTERVAL,
            ..pose
        };
        assert_eq!(
            history
                .latest_fresh(confirmed, start + SAMPLE_INTERVAL)
                .unwrap()
                .1,
            MovementProvenance::BotPrediction
        );
        let changed = VisionContext {
            owner: VisionOwner {
                movement: MovementId(9),
                ..confirmed.owner
            },
            ..confirmed
        };
        assert!(
            history
                .latest_fresh(changed, start + SAMPLE_INTERVAL)
                .is_none()
        );
        sample(&mut history, confirmed, start + SAMPLE_INTERVAL, None);
        assert!(
            history
                .latest_fresh(confirmed, start + SAMPLE_INTERVAL)
                .is_none()
        );
    }

    #[test]
    fn two_distinct_scans_at_same_fresh_pose_repair_only_stalled_or_failed_route() {
        let start = Instant::now();
        let mut history = LocalVisionHistory::default();
        let pose = context(start);
        sample(&mut history, pose, start, Some(VisionCell::Blocked));
        assert!(!history.should_replan(pose, start, VisionRouteState::Failed, start));
        let now = start + SAMPLE_INTERVAL;
        sample(&mut history, pose, now, Some(VisionCell::Blocked));
        for state in [VisionRouteState::Planning, VisionRouteState::Progressing] {
            assert!(!history.should_replan(pose, now, state, start));
        }
        assert!(
            !history.should_replan(
                pose,
                now,
                VisionRouteState::Stalled,
                start + Duration::from_millis(1)
            ),
            "actual progress after first scan invalidates the streak"
        );
        assert!(history.should_replan(pose, now, VisionRouteState::Failed, start));
        assert!(
            !history.should_replan(pose, now, VisionRouteState::Failed, start),
            "one repair per cooldown"
        );
        assert!(history.latest().unwrap().verified_center_blocked());
    }

    #[test]
    fn unverified_or_unsafe_rays_break_the_consecutive_blocked_streak() {
        for middle in [
            None,
            Some(VisionCell::Unknown),
            Some(VisionCell::Occluded),
            Some(VisionCell::UnsafeDrop),
            Some(VisionCell::Clear),
        ] {
            let start = Instant::now();
            let mut history = LocalVisionHistory::default();
            let pose = context(start);
            sample(&mut history, pose, start, Some(VisionCell::Blocked));
            sample(&mut history, pose, start + SAMPLE_INTERVAL, middle);
            let now = start + SAMPLE_INTERVAL * 2;
            sample(&mut history, pose, now, Some(VisionCell::Blocked));
            assert!(!history.should_replan(pose, now, VisionRouteState::Failed, start));
        }
    }

    #[test]
    fn ownership_route_map_and_spatial_changes_discard_old_requests() {
        let start = Instant::now();
        let original = context(start);
        let variants = [
            VisionContext {
                owner: VisionOwner {
                    movement: MovementId(5),
                    ..original.owner
                },
                ..original
            },
            VisionContext {
                owner: VisionOwner {
                    ownership: OwnershipGeneration(1),
                    ..original.owner
                },
                ..original
            },
            VisionContext {
                owner: VisionOwner {
                    permission: PermissionRevision(1),
                    ..original.owner
                },
                ..original
            },
            VisionContext {
                owner: VisionOwner {
                    mission: MissionRevision(1),
                    ..original.owner
                },
                ..original
            },
            VisionContext {
                owner: VisionOwner {
                    route_revision: Some(2),
                    ..original.owner
                },
                ..original
            },
            VisionContext {
                owner: VisionOwner {
                    epoch: MovementEpoch(1),
                    ..original.owner
                },
                ..original
            },
            VisionContext {
                owner: VisionOwner {
                    mover: EntityId(13),
                    ..original.owner
                },
                ..original
            },
            VisionContext {
                origin: WorldPosition {
                    map: 2,
                    ..original.origin
                },
                ..original
            },
            VisionContext {
                origin: WorldPosition {
                    point: Vec3::new(4., 0., 0.),
                    ..original.origin
                },
                ..original
            },
            VisionContext {
                facing: 1.0,
                ..original
            },
        ];
        for changed in variants {
            let mut history = LocalVisionHistory::default();
            sample(&mut history, original, start, Some(VisionCell::Blocked));
            let request = history
                .begin_sample(original, start + SAMPLE_INTERVAL)
                .unwrap();
            assert!(!history.record(
                request,
                changed,
                start + SAMPLE_INTERVAL,
                Some(frame(request, VisionCell::Blocked))
            ));
            assert!(history.latest().is_none());
            assert!(!history.should_replan(
                changed,
                start + SAMPLE_INTERVAL,
                VisionRouteState::Failed,
                start
            ));
        }
    }

    #[test]
    fn request_age_includes_queue_time_and_requires_fresh_position_evidence() {
        let start = Instant::now();
        let mut history = LocalVisionHistory::default();
        let pose = context(start);
        let request = history.begin_sample(pose, start).unwrap();
        let delayed_now = start + MAX_AGE + Duration::from_millis(1);
        let delayed_pose = VisionContext {
            position_observed_at: delayed_now,
            ..pose
        };
        let mut delayed = frame(request, VisionCell::Blocked);
        delayed.sampled_at = delayed_now;
        assert!(!history.record(request, delayed_pose, delayed_now, Some(delayed)));
        assert!(history.latest().is_none());
        assert!(
            history.begin_sample(pose, delayed_now).is_none(),
            "no fresh pose"
        );
        let next = history.begin_sample(delayed_pose, delayed_now).unwrap();
        assert!(history.record(next, delayed_pose, delayed_now, None));
        assert!(!history.should_replan(delayed_pose, delayed_now, VisionRouteState::Failed, start));
    }

    #[test]
    fn cooldown_survives_route_replacement_but_allows_new_fresh_evidence_later() {
        let start = Instant::now();
        let mut history = LocalVisionHistory::default();
        let pose = context(start);
        sample(&mut history, pose, start, Some(VisionCell::Blocked));
        let repaired_at = start + SAMPLE_INTERVAL;
        sample(&mut history, pose, repaired_at, Some(VisionCell::Blocked));
        assert!(history.should_replan(pose, repaired_at, VisionRouteState::Stalled, start));
        history.clear();
        let route_changed = VisionContext {
            owner: VisionOwner {
                route_revision: Some(2),
                ..pose.owner
            },
            ..pose
        };
        sample(
            &mut history,
            route_changed,
            repaired_at + SAMPLE_INTERVAL,
            Some(VisionCell::Blocked),
        );
        sample(
            &mut history,
            route_changed,
            repaired_at + SAMPLE_INTERVAL * 2,
            Some(VisionCell::Blocked),
        );
        assert!(!history.should_replan(
            route_changed,
            repaired_at + SAMPLE_INTERVAL * 2,
            VisionRouteState::Stalled,
            start
        ));
        let next = repaired_at + REPLAN_COOLDOWN;
        let new_pose = VisionContext {
            position_observed_at: next,
            ..route_changed
        };
        sample(&mut history, new_pose, next, Some(VisionCell::Blocked));
        sample(
            &mut history,
            new_pose,
            next + SAMPLE_INTERVAL,
            Some(VisionCell::Blocked),
        );
        assert!(history.should_replan(
            new_pose,
            next + SAMPLE_INTERVAL,
            VisionRouteState::Stalled,
            next
        ));
    }
    #[test]
    fn giver_environment_history_is_exact_to_target_work_world_owner_and_age() {
        let now = Instant::now();
        let pose = context(now);
        let mut history = LocalVisionHistory::default();
        let target = GiverEnvironmentTarget {
            giver: EntityId(7),
            entry: 197,
            position: WorldPosition {
                point: Vec3::new(1., 0., 0.),
                ..pose.origin
            },
            quest: Some(783),
            work: QuestWorkId(3),
            world_entry: StateRevision(1),
        };
        let request = history
            .begin_sample_with_environment(
                pose,
                now,
                EnvironmentRequest {
                    travel: false,
                    giver: Some(target),
                    tables: None,
                },
            )
            .unwrap();
        assert!(history.record_scan(
            request,
            pose,
            now,
            VisionScan {
                frame: Some(frame(request, VisionCell::Clear)),
                ..Default::default()
            }
        ));
        let observed = history.latest_giver_environment(pose, target, now).unwrap();
        assert!(
            observed.player.is_none() && observed.giver.is_none(),
            "missing static evidence remains Unknown"
        );
        for different in [
            GiverEnvironmentTarget {
                giver: EntityId(8),
                ..target
            },
            GiverEnvironmentTarget {
                position: WorldPosition {
                    point: Vec3::new(1.1, 0., 0.),
                    ..target.position
                },
                ..target
            },
            GiverEnvironmentTarget {
                work: QuestWorkId(4),
                ..target
            },
            GiverEnvironmentTarget {
                world_entry: StateRevision(2),
                ..target
            },
        ] {
            assert!(
                history
                    .latest_giver_environment(pose, different, now)
                    .is_none()
            );
        }
        let mut other_owner = pose;
        other_owner.owner.ownership = OwnershipGeneration(2);
        assert!(
            history
                .latest_giver_environment(other_owner, target, now)
                .is_none()
        );
        assert!(
            history
                .latest_giver_environment(pose, target, now + MAX_AGE + Duration::from_millis(1))
                .is_none()
        );
        assert!(
            LocalVisionHistory::default()
                .latest_giver_environment(pose, target, now)
                .is_none(),
            "another lane has no shared giver evidence"
        );
        assert!(
            history.latest_environment(pose, now).is_none(),
            "diagnostics cannot establish mount admission"
        );
    }

    #[test]
    #[ignore = "requires verified actual extracted MMAP/VMAP/DBC data; independent same-map indoor/outdoor controls, not an entrance witness"]
    fn giver_environment_separates_real_indoor_and_outdoor_controls_without_mount_request() {
        use wow_navigation::environment::LocalEnvironment;
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let metadata = wow_policy::combat::spells::travel_metadata().unwrap();
        assert!(
            wow_infra::world_knowledge::generate::verify_hashed_files(
                &root.join("dbc"),
                &metadata.source.sha256
            )
            .unwrap()
            .current()
        );
        let controller = MovementController::new_with_mmaps_and_vmaps(
            wow_navigation::TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap();
        let control = |points: &[(f32, f32, f32)], expected| {
            points
                .iter()
                .map(|&(x, y, z)| WorldPosition {
                    map: 0,
                    point: Vec3::new(x, y, z),
                    orientation: 0.,
                })
                .find(|&p| {
                    controller
                        .local_environment(p, &metadata.environment)
                        .environment
                        == expected
                })
                .expect("known same-map control")
        };
        let indoor = control(
            &[
                (-6178.96, 131.833, 425.442),
                (-6131.969, 75.54, 417.728),
                (-5671.266, 722.6027, 388.87793),
            ],
            LocalEnvironment::Indoor,
        );
        let outdoor = control(
            &[
                (-9159.686, -99.639, 74.899),
                (-8994.61, -107.461, 85.808),
                (-5585.736, -476.40277, 397.6889),
            ],
            LocalEnvironment::Outdoor,
        );
        let now = Instant::now();
        let pose = VisionContext {
            origin: outdoor,
            ..context(now)
        };
        let target = GiverEnvironmentTarget {
            giver: EntityId(7),
            entry: 1,
            position: indoor,
            quest: Some(42),
            work: QuestWorkId(3),
            world_entry: StateRevision(1),
        };
        let mut history = LocalVisionHistory::default();
        let request = history
            .begin_sample_with_environment(
                pose,
                now,
                EnvironmentRequest {
                    travel: false,
                    giver: Some(target),
                    tables: Some(&metadata.environment),
                },
            )
            .unwrap();
        let environment = controller.local_environment(outdoor, &metadata.environment);
        let giver_environment = controller.local_environment(indoor, &metadata.environment);
        let complete = Instant::now();
        assert!(history.record_scan(
            request,
            pose,
            complete,
            VisionScan {
                frame: Some(frame(request, VisionCell::Clear)),
                environment: Some(environment),
                giver_environment: Some(giver_environment)
            }
        ));
        let observed = history
            .latest_giver_environment(pose, target, complete)
            .unwrap();
        assert_eq!(
            observed.player.unwrap().environment,
            LocalEnvironment::Outdoor
        );
        assert_eq!(
            observed.giver.unwrap().environment,
            LocalEnvironment::Indoor
        );
        assert!(history.latest_environment(pose, complete).is_none());
        // Captured observed Abbey entry 197 position, represented exactly at
        // WorldPosition's f32 precision. This only classifies current static
        // assets at the XYZ; no server-phase or entrance claim.
        let abbey = WorldPosition {
            map: 0,
            point: Vec3::new(-8902.59, -162.606, 82.0223),
            orientation: 1.9241294,
        };
        let captured = controller.local_environment(abbey, &metadata.environment);
        let fresh = captured.is_fresh(Instant::now(), abbey);
        println!(
            "captured_abbey_entry197_position={abbey:?} local_static_environment={:?} source={:?} fresh={fresh}",
            captured.environment, captured.source
        );
        println!(
            "independent_outdoor_control={outdoor:?} local_static_environment={:?} source={:?}",
            observed.player.unwrap().environment,
            observed.player.unwrap().source
        );
        if captured.environment == LocalEnvironment::Unknown {
            assert_eq!(
                captured.source,
                wow_navigation::environment::EnvironmentSource::Unknown
            );
            assert!(!fresh);
        } else {
            assert_ne!(
                captured.source,
                wow_navigation::environment::EnvironmentSource::Unknown
            );
            assert!(fresh);
        }
    }
}
